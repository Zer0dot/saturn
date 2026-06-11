use dioxus::prelude::*;

use crate::components::shell::{AddProviderModal, LabeledTextarea, ModalBackdrop};
use crate::helpers::errors::report_api_error;
use crate::helpers::format::truncate_text;
use crate::helpers::provider_models::{label_for, prefill_tiers, PROVIDERS};
use crate::models::{
    CurrentUserState, CustomProvider, GithubAuthState, ModelsState, ProviderKeysState,
    TierModelsState, TierName, ToastKind, ToastState, UsersState,
};
use crate::net::api;

#[component]
pub fn SettingsModal(on_close: EventHandler) -> Element {
    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: "fixed inset-0 bg-black/50 z-50 flex items-center justify-center".to_string(),
            div {
                class: "relative shadow-2xl w-[440px] max-h-[85vh] flex flex-col",
                style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }
                div {
                    class: "flex items-center justify-between p-4 border-b border-gray-700",
                    div {
                        class: "flex items-center gap-2",
                        span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                        h3 {
                            class: "font-mono text-[11px] text-cream font-bold",
                            style: "letter-spacing: 0.22em;",
                            "SETTINGS"
                        }
                    }
                    button {
                        class: "text-mute hover:text-cream text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }
                div {
                    class: "flex-1 overflow-y-auto",
                    ProviderKeysSection {}
                    div { class: "border-t border-gray-800" }
                    CustomProvidersSection {}
                    div { class: "border-t border-gray-800" }
                    TierModelsSection {}
                    div { class: "border-t border-gray-800" }
                    DefaultTierSection {}
                    div { class: "border-t border-gray-800" }
                    DefaultReasoningEffortSection {}
                    div { class: "border-t border-gray-800" }
                    SystemPromptSection { on_close }
                    div { class: "border-t border-gray-800" }
                    DisplayNameSection {}
                    div { class: "border-t border-gray-800" }
                    GithubSection {}
                }
            }
        }
    }
}

#[component]
fn SystemPromptSection(on_close: EventHandler) -> Element {
    let mut prompt_text = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut loaded = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    use_effect(move || {
        if !loaded() {
            wasm_bindgen_futures::spawn_local(async move {
                match api::fetch_system_prompt().await {
                    Ok(Some(val)) => prompt_text.set(val),
                    Ok(None) => prompt_text.set(String::new()),
                    Err(e) => error_msg.set(Some(e)),
                }
                loaded.set(true);
            });
        }
    });

    let save_handler = move |_| {
        let text = prompt_text.read().clone();
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_system_prompt(&text).await {
                Ok(()) => {
                    saving.set(false);
                    on_close.call(());
                }
                Err(e) => {
                    error_msg.set(Some(e));
                    saving.set(false);
                }
            }
        });
    };

    let save_text = if saving() { "Saving..." } else { "Save" };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "System Prompt Addendum"
            }
            p {
                class: "text-xs text-gray-500",
                "Text appended to every agent's system prompt. Read fresh each turn."
            }
            LabeledTextarea {
                label: "".to_string(),
                placeholder: "Enter system prompt addendum...".to_string(),
                value: prompt_text.read().clone(),
                rows: 6u32,
                on_input: move |v| prompt_text.set(v),
            }
            if let Some(ref err) = *error_msg.read() {
                p {
                    class: "text-xs text-red-400",
                    "{err}"
                }
            }
            div {
                class: "flex justify-end",
                button {
                    class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50",
                    class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: saving(),
                    onclick: save_handler,
                    "{save_text}"
                }
            }
        }
    }
}

#[component]
fn GithubSection() -> Element {
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let state = github_auth.read().clone();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "GitHub"
            }
            {
                match state {
                    GithubAuthState::Unknown => rsx! {
                        p {
                            class: "text-xs text-gray-500",
                            "Loading GitHub connection status..."
                        }
                    },
                    GithubAuthState::NotConfigured => rsx! {
                        p {
                            class: "text-xs text-gray-500",
                            "GitHub integration is not available on this server."
                        }
                        p {
                            class: "text-[10px] text-gray-600",
                            "Ask the operator to set "
                            code { class: "text-gray-500", "SATURN_GITHUB__CLIENT_ID" }
                            " and related env vars."
                        }
                    },
                    GithubAuthState::Disconnected => rsx! { GithubDisconnectedView {} },
                    GithubAuthState::Connected { login, name, scopes, connected_by } => rsx! {
                        GithubConnectedView {
                            login, name, scopes, connected_by,
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn GithubDisconnectedView() -> Element {
    rsx! {
        p {
            class: "text-xs text-gray-500",
            "Agents cannot push to GitHub or create PRs until a user connects an account."
        }
        div {
            class: "flex justify-end",
            a {
                class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline inline-flex items-center gap-1.5",
                href: "/api/v1/auth/github/start",
                GithubLogo { size: 14 }
                "Connect GitHub"
            }
        }
    }
}

#[component]
fn GithubConnectedView(
    login: String,
    name: Option<String>,
    scopes: String,
    connected_by: Option<crate::models::UserRef>,
) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut github_auth = use_context::<Signal<GithubAuthState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let mut disconnecting = use_signal(|| false);
    let mut show_help = use_signal(|| false);

    // Disconnect permission: only the user who connected can disconnect.
    // Edge case: if connected_by is absent (that Saturn user was deleted), the
    // connection is "orphaned" — allow anyone to clean it up.
    let current_user_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let can_disconnect = match &connected_by {
        Some(cb) => current_user_id.as_ref() == Some(&cb.id),
        None => true,
    };

    let disconnect_tooltip = if can_disconnect {
        "Disconnect GitHub"
    } else {
        "Only the user who connected can disconnect"
    };

    let connected_login = login.clone();
    let connected_by_name = connected_by.as_ref().map(|cb| cb.display_name.clone());
    let disconnect = move |_| {
        if !can_disconnect || disconnecting() {
            return;
        }
        // Plain window.confirm — same pattern as other destructive actions
        let confirm_msg = match &connected_by_name {
            Some(who) => format!(
                "Disconnect @{connected_login} (connected by @{who})? Agents will immediately lose the ability to push to GitHub or create PRs."
            ),
            None => format!(
                "Disconnect @{connected_login}? Agents will immediately lose the ability to push to GitHub or create PRs."
            ),
        };
        let confirmed = web_sys::window()
            .and_then(|w| w.confirm_with_message(&confirm_msg).ok())
            .unwrap_or(false);
        if !confirmed {
            return;
        }

        disconnecting.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::post_github_disconnect().await {
                Ok(()) => {
                    // Optimistic update — the SSE github.disconnected event
                    // will also arrive and flip state, but this snaps the UI
                    // immediately for the acting user.
                    github_auth.set(GithubAuthState::Disconnected);
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Disconnect failed: {e}"));
                }
            }
            disconnecting.set(false);
        });
    };

    let display_name = name.unwrap_or_else(|| login.clone());
    let has_profile_name = display_name != login;

    rsx! {
        div {
            class: "flex items-start gap-2",
            GithubLogo { size: 16 }
            div {
                class: "flex-1 flex flex-col gap-0.5 min-w-0",
                div {
                    class: "flex items-center gap-1.5 flex-wrap",
                    span {
                        class: "text-sm text-gray-200 font-medium",
                        "@{login}"
                    }
                    if has_profile_name {
                        span {
                            class: "text-xs text-gray-500",
                            "({display_name})"
                        }
                    }
                    // Inline (?) help icon explaining commit attribution
                    button {
                        class: "text-gray-500 hover:text-gray-300 text-[10px] w-4 h-4 rounded-full border border-gray-700 hover:border-gray-500 flex items-center justify-center leading-none",
                        onclick: move |_| {
                            let cur = show_help();
                            show_help.set(!cur);
                        },
                        title: "About commit attribution",
                        "?"
                    }
                }
                if !scopes.is_empty() {
                    p {
                        class: "text-[11px] text-gray-500",
                        "Scopes: {scopes}"
                    }
                }
                if let Some(cb) = connected_by.as_ref() {
                    p {
                        class: "text-[11px] text-gray-500",
                        "Connected by @{cb.display_name}"
                    }
                } else {
                    p {
                        class: "text-[11px] text-amber-400/80",
                        "Connected by a deleted user — anyone can disconnect."
                    }
                }
                if show_help() {
                    div {
                        class: "mt-1 text-[11px] text-gray-400 bg-gray-800/60 border border-gray-700 rounded p-2 leading-relaxed",
                        "Agent commits appear on GitHub as @{login} regardless of which Saturn user spawned them. The ",
                        em { "connected by" }
                        " field only tracks who linked the GitHub account in this app — it does not appear in git history."
                    }
                }
            }
        }
        div {
            class: "flex justify-end",
            button {
                class: "text-xs px-3 py-1.5 bg-rose-900/60 hover:bg-rose-900 text-rose-200 rounded border border-rose-800/60 disabled:opacity-40 disabled:cursor-not-allowed",
                disabled: !can_disconnect || disconnecting(),
                title: "{disconnect_tooltip}",
                onclick: disconnect,
                if disconnecting() { "Disconnecting..." } else { "Disconnect" }
            }
        }
    }
}

// ============================================================================
// BYOK provider-keys + tier-model sections
// ============================================================================

#[component]
fn ProviderKeysSection() -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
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
        // Snapshot the "was already set" bit BEFORE the wire flips the bool
        // so the toast can distinguish first-time set vs overwrite. The
        // contract is UPSERT — both are 204 — but the user wants different
        // feedback.
        let was_set = provider_keys.read().summary.get(&provider);
        saving.set(true);
        error_msg.set(None);
        // Local signals (`saving`, `key_input`, `error_msg`) live with this
        // component instance; if the user closes the modal mid-save, the
        // conditional `if settings_modal_open { SettingsModal {} }` in toolbar
        // unmounts the subtree and drops the signal storage. Resolved future
        // writing through .set() would panic. try_write() short-circuits
        // cleanly on a dropped signal. Toasts is a context signal
        // (app-lifetime), so .write() is fine there.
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
                    // Inline `error_msg` IS the user-facing channel for save
                    // failures — the toast would just say the same thing in
                    // an uglier voice (raw wire status text). Console-log
                    // the unfriendly form for debugging without surfacing it.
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
            // Add-key row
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
            // Set providers — clickable Remove rows
            if any_set {
                div {
                    class: "flex flex-col gap-1.5 pt-1",
                    for p in PROVIDERS.iter().filter(|p| summary.get(p.id)) {
                        ProviderKeyRow { provider_id: p.id, provider_label: p.label }
                    }
                }
            } else {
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
            // try_write — row may have been unmounted by SSE-driven re-render
            // when the parent's `if any_set` flips false.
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

/// Map common 400-code error strings from Saturn's BYOK endpoint to a
/// user-readable line. Catches the two documented 400 codes; everything else
/// (401, 5xx, network) collapses to a generic retry prompt rather than
/// dumping raw status text into the modal.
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

// ============================================================================
// Custom providers — user-registered OpenAI-compatible endpoints. Distinct from
// the BYOK "API Keys" section above: a separate Saturn store, its own key,
// never surfaced in `/provider-keys`. List is fetched lazily on Settings open
// and refetched after each mutation; the spawn picker stays fresh via the
// `models.updated` SSE handler.
// ============================================================================

#[component]
fn CustomProvidersSection() -> Element {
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

#[component]
fn TierModelsSection() -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);

    let summary = provider_keys.read().summary.clone();
    // Dispatchable set comes from Saturn's `/models` registry now —
    // server-computed snapshot against the live BYOK state. Used to be
    // hardcoded in `provider_models.rs`; switched once Saturn shipped the
    // endpoint so new aliases (operator [models.*] entries, future
    // built-ins) surface without a visualizer release.
    let aliases = models_registry.read().dispatchable_ids();
    let state = tier_models.read().clone();

    let (pf_cheap, pf_normal, pf_powerful) = prefill_tiers(&summary);
    let prefill_available = pf_cheap.is_some() || pf_normal.is_some() || pf_powerful.is_some();

    // Did the prefill actually differ from current state? Don't show the button
    // when current tiers already match the recommendation.
    let prefill_would_change = (pf_cheap.is_some_and(|v| v != state.tiers.cheap))
        || (pf_normal.is_some_and(|v| v != state.tiers.normal))
        || (pf_powerful.is_some_and(|v| v != state.tiers.powerful));

    // If a prefill recommendation references an alias the server doesn't
    // consider dispatchable right now (e.g. user has Anthropic-key but the
    // `/models` registry hasn't loaded yet), skip the button — the
    // recommendation could just confuse the user.
    let prefill_aliases_dispatchable = [pf_cheap, pf_normal, pf_powerful]
        .iter()
        .flatten()
        .all(|alias| aliases.iter().any(|a| a == alias));

    // Which tiers point at an alias that isn't currently dispatchable. Drives
    // the warning banner — common case is the user reshuffled BYOK keys
    // after running Auto-prefill once, leaving tier-models pointed at a
    // provider they no longer have a key for. Saturn errors at dispatch
    // ("no provider key for {provider}") but the visualizer can surface
    // the mismatch up-front.
    let broken_tiers: Vec<&'static str> = [
        ("Cheap", &state.tiers.cheap),
        ("Normal", &state.tiers.normal),
        ("Powerful", &state.tiers.powerful),
    ]
    .iter()
    .filter(|(_, alias)| !alias.is_empty() && !aliases.iter().any(|a| a == *alias))
    .map(|(name, _)| *name)
    .collect();

    let do_prefill = move |_| {
        if saving() {
            return;
        }
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let mut ok = false;
            match api::set_tier_models(pf_cheap, pf_normal, pf_powerful).await {
                Ok(()) => {
                    // Wait for Saturn to confirm via refetch — no optimistic
                    // write. SSE handler skips its refetch while
                    // tier_models_pending > 0, so this refetch is canonical.
                    match api::fetch_tier_models().await {
                        Ok(fresh) => {
                            {
                                let mut st = tier_models.write();
                                st.tiers = fresh;
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            toasts
                                .write()
                                .push(ToastKind::Success, "Tier defaults set".to_string());
                            ok = true;
                        }
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Refetch tier models", &e);
                        }
                    }
                }
                Err(e) => {
                    {
                        let mut st = tier_models.write();
                        if st.tier_models_pending > 0 {
                            st.tier_models_pending -= 1;
                        }
                    }
                    report_api_error(&mut toasts, "Set tier models", e);
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                if let Ok(mut js) = just_saved.try_write() {
                    *js = true;
                }
                let mut js = just_saved;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    if let Ok(mut s) = js.try_write() {
                        *s = false;
                    }
                });
            }
        });
    };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            div {
                class: "flex items-center justify-between gap-2",
                h4 {
                    class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                    "Model Tiers"
                }
                if prefill_available && prefill_would_change && prefill_aliases_dispatchable {
                    div {
                        class: "flex items-center gap-1.5",
                        button {
                            class: "text-[11px] px-2 py-0.5 rounded border border-gold/50 text-gold hover:bg-gold/10 disabled:opacity-50",
                            disabled: saving(),
                            onclick: do_prefill,
                            "Auto-prefill from keys"
                        }
                        span {
                            class: "w-4 text-center text-xs flex-shrink-0",
                            if saving() {
                                span { class: "inline-block animate-spin text-mute", title: "Saving…", "⟳" }
                            } else if just_saved() {
                                span { class: "text-gold", title: "Saved", "✓" }
                            }
                        }
                    }
                }
            }
            p {
                class: "text-xs text-gray-500",
                "Which model each tier maps to. Agents that don't pin a model use the default tier below."
            }
            if aliases.is_empty() {
                p {
                    class: "text-[11px] text-amber-400/80",
                    "No dispatchable models yet — add an Anthropic or Moonshot key above."
                }
            } else if !broken_tiers.is_empty() {
                // Tier-config drift after a BYOK change. The Auto-prefill
                // button above is the one-click fix when the heuristic
                // resolves; otherwise the user has to pick a new alias for
                // each broken tier manually.
                div {
                    class: "text-[11px] text-amber-400/80 bg-amber-950/30 border border-amber-700/40 rounded px-2 py-1.5",
                    {
                        let tiers_list = broken_tiers.join(", ");
                        rsx! {
                            "{tiers_list} point at a model whose provider has no key set. "
                            if prefill_aliases_dispatchable {
                                "Click "
                                em { "Auto-prefill from keys" }
                                " above to fix, or pick a new model below."
                            } else {
                                "Pick a new model below, or add an Anthropic or Moonshot key above."
                            }
                        }
                    }
                }
            }
            TierRow { tier: TierName::Cheap,    current: state.tiers.cheap.clone(),    aliases: aliases.clone() }
            TierRow { tier: TierName::Normal,   current: state.tiers.normal.clone(),   aliases: aliases.clone() }
            TierRow { tier: TierName::Powerful, current: state.tiers.powerful.clone(), aliases: aliases.clone() }
        }
    }
}

#[component]
fn TierRow(tier: TierName, current: String, aliases: Vec<String>) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);
    // Local pending value lets the dropdown visually retain the user's pick
    // while the POST + refetch round-trip is in flight. NOT an optimistic
    // write to `TierModelsState` — only this dropdown reads it; other
    // components (per-agent dropdown, default-tier button) keep seeing the
    // canonical cached value until the refetch lands.
    let mut pending: Signal<Option<String>> = use_signal(|| None);

    let tier_label = match tier {
        TierName::Cheap => "Cheap",
        TierName::Normal => "Normal",
        TierName::Powerful => "Powerful",
    };

    let pending_val = pending.read().clone();
    let displayed = pending_val.clone().unwrap_or_else(|| current.clone());
    // `displayed` may not be in the dispatchable-aliases list (e.g. provider
    // key was removed but the tier still points at it). Surface it as a
    // disabled option so the dropdown reflects reality.
    let current_in_list = aliases.iter().any(|a| a == &displayed);
    let displayed_for_handler = displayed.clone();
    // Grouped dispatchable entries + a label for the currently-stored value so
    // the dropdown reads as friendly labels under provider headings rather than
    // raw genai ids (e.g. `openai::minimax-m2.7`). Value stays the id, so the
    // save/validation path below is unchanged.
    let (grouped, displayed_label) = {
        let reg = models_registry.read();
        (
            reg.dispatchable_grouped(),
            reg.label_for(&displayed)
                .unwrap_or_else(|| displayed.clone()),
        )
    };

    let on_change = move |evt: Event<FormData>| {
        if saving() {
            return;
        }
        let value = evt.value();
        if value.is_empty() || value == displayed_for_handler {
            return;
        }
        pending.set(Some(value.clone()));
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let res = match tier {
                TierName::Cheap => api::set_tier_models(Some(&value), None, None).await,
                TierName::Normal => api::set_tier_models(None, Some(&value), None).await,
                TierName::Powerful => api::set_tier_models(None, None, Some(&value)).await,
            };
            let mut ok = false;
            match res {
                Ok(()) => match api::fetch_tier_models().await {
                    Ok(fresh) => {
                        // Diagnostic: warn if Saturn didn't actually persist
                        // what we just POSTed. Common cause is a Saturn-side
                        // persistence bug — the POST returns 204 but the row
                        // doesn't update.
                        let actual = match tier {
                            TierName::Cheap => fresh.cheap.clone(),
                            TierName::Normal => fresh.normal.clone(),
                            TierName::Powerful => fresh.powerful.clone(),
                        };
                        if actual != value {
                            web_sys::console::warn_1(&format!(
                                "[tier-models] POSTed {tier:?}={value} but Saturn returned {actual} on refetch"
                            ).into());
                        }
                        {
                            let mut st = tier_models.write();
                            st.tiers = fresh;
                            if st.tier_models_pending > 0 {
                                st.tier_models_pending -= 1;
                            }
                        }
                        ok = true;
                    }
                    Err(e) => {
                        {
                            let mut st = tier_models.write();
                            if st.tier_models_pending > 0 {
                                st.tier_models_pending -= 1;
                            }
                        }
                        report_api_error(&mut toasts, "Refetch tier models", &e);
                    }
                },
                Err(e) => {
                    {
                        let mut st = tier_models.write();
                        if st.tier_models_pending > 0 {
                            st.tier_models_pending -= 1;
                        }
                    }
                    report_api_error(&mut toasts, "Set tier model", e);
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if let Ok(mut p) = pending.try_write() {
                *p = None;
            }
            if ok {
                if let Ok(mut js) = just_saved.try_write() {
                    *js = true;
                }
                let mut js = just_saved;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    if let Ok(mut s) = js.try_write() {
                        *s = false;
                    }
                });
            }
        });
    };

    let on_reset = move |_| {
        if saving() {
            return;
        }
        saving.set(true);
        tier_models.write().tier_models_pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let mut ok = false;
            match api::delete_tier_model(tier).await {
                // Success toast — the visible result (dropdown swap) only fires
                // if the compile default differs from the previous value, so a
                // silent success leaves the user wondering whether the click
                // registered. Toast gives unconditional feedback.
                Ok(()) => {
                    toasts.write().push(
                        ToastKind::Info,
                        format!(
                            "{} tier reset to default",
                            match tier {
                                TierName::Cheap => "Cheap",
                                TierName::Normal => "Normal",
                                TierName::Powerful => "Powerful",
                            }
                        ),
                    );
                    // Explicit refetch because the SSE handler skips its refetch
                    // while `tier_models_pending` is non-zero.
                    match api::fetch_tier_models().await {
                        Ok(fresh) => {
                            {
                                let mut st = tier_models.write();
                                st.tiers = fresh;
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            ok = true;
                        }
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.tier_models_pending > 0 {
                                    st.tier_models_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Refetch tier models", &e);
                        }
                    }
                }
                Err(e) => {
                    {
                        let mut st = tier_models.write();
                        if st.tier_models_pending > 0 {
                            st.tier_models_pending -= 1;
                        }
                    }
                    report_api_error(&mut toasts, "Reset tier model", e);
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                if let Ok(mut js) = just_saved.try_write() {
                    *js = true;
                }
                let mut js = just_saved;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    if let Ok(mut s) = js.try_write() {
                        *s = false;
                    }
                });
            }
        });
    };

    rsx! {
        div {
            class: "flex items-center gap-2",
            span {
                class: "text-xs text-mute w-20 flex-shrink-0",
                "{tier_label}"
            }
            select {
                class: "flex-1 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold disabled:opacity-50",
                disabled: saving() || aliases.is_empty(),
                value: "{displayed}",
                onchange: on_change,
                if !current_in_list && !displayed.is_empty() {
                    option {
                        value: "{displayed}",
                        selected: true,
                        disabled: true,
                        "{displayed_label} (no key)"
                    }
                }
                for (group_label, entries) in grouped.iter() {
                    optgroup {
                        label: "{group_label}",
                        for (id, label) in entries.iter() {
                            option {
                                value: "{id}",
                                selected: id == &displayed,
                                "{label}"
                            }
                        }
                    }
                }
            }
            button {
                class: "text-[11px] px-2 py-1 rounded text-mute hover:text-cream hover:bg-gray-800 disabled:opacity-30 flex-shrink-0",
                title: "Reset to compile default",
                disabled: saving(),
                onclick: on_reset,
                "Reset"
            }
            span {
                class: "w-4 text-center text-xs flex-shrink-0",
                if saving() {
                    span { class: "inline-block animate-spin text-mute", title: "Saving…", "⟳" }
                } else if just_saved() {
                    span { class: "text-gold", title: "Saved", "✓" }
                }
            }
        }
    }
}

#[component]
fn DefaultTierSection() -> Element {
    let tier_models = use_context::<Signal<TierModelsState>>();
    let current = tier_models.read().default_tier;

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Default Tier"
            }
            p {
                class: "text-xs text-gray-500",
                "Tier used by agents that don't pin a model."
            }
            div {
                class: "flex gap-2",
                DefaultTierButton { tier: TierName::Cheap,    current }
                DefaultTierButton { tier: TierName::Normal,   current }
                DefaultTierButton { tier: TierName::Powerful, current }
            }
        }
    }
}

#[component]
fn DefaultTierButton(tier: TierName, current: TierName) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);

    // Show the resolved alias alongside the tier name (e.g. "Cheap (haiku)")
    // so the user can see at a glance which model each tier maps to.
    let alias = {
        let st = tier_models.read();
        match tier {
            TierName::Cheap => st.tiers.cheap.clone(),
            TierName::Normal => st.tiers.normal.clone(),
            TierName::Powerful => st.tiers.powerful.clone(),
        }
    };
    let tier_name = match tier {
        TierName::Cheap => "Cheap",
        TierName::Normal => "Normal",
        TierName::Powerful => "Powerful",
    };
    let label = if alias.is_empty() {
        tier_name.to_string()
    } else {
        format!("{tier_name} ({alias})")
    };
    let is_current = tier == current;

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50 flex items-center justify-center gap-1",
            class: if is_current { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
            disabled: saving() || is_current,
            onclick: move |_| {
                if saving() { return; }
                saving.set(true);
                tier_models.write().default_tier_pending += 1;
                wasm_bindgen_futures::spawn_local(async move {
                    let mut ok = false;
                    match api::set_default_tier(tier).await {
                        Ok(()) => {
                            // No optimistic write — refetch is authoritative.
                            // SSE handler skips its refetch while
                            // default_tier_pending > 0.
                            match api::fetch_default_tier().await {
                                Ok(fresh) => {
                                    {
                                        let mut st = tier_models.write();
                                        st.default_tier = fresh;
                                        if st.default_tier_pending > 0 {
                                            st.default_tier_pending -= 1;
                                        }
                                    }
                                    ok = true;
                                }
                                Err(e) => {
                                    {
                                        let mut st = tier_models.write();
                                        if st.default_tier_pending > 0 {
                                            st.default_tier_pending -= 1;
                                        }
                                    }
                                    report_api_error(&mut toasts, "Refetch default tier", &e);
                                }
                            }
                        }
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.default_tier_pending > 0 {
                                    st.default_tier_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Set default tier", e);
                        }
                    }
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                    if ok {
                        if let Ok(mut js) = just_saved.try_write() {
                            *js = true;
                        }
                        let mut js = just_saved;
                        wasm_bindgen_futures::spawn_local(async move {
                            gloo_timers::future::TimeoutFuture::new(1500).await;
                            if let Ok(mut s) = js.try_write() {
                                *s = false;
                            }
                        });
                    }
                });
            },
            "{label}"
            if saving() {
                span { class: "inline-block animate-spin", title: "Saving…", "⟳" }
            } else if just_saved() {
                span { title: "Saved", "✓" }
            }
        }
    }
}

/// Global default reasoning effort. Applied to every agent that doesn't pin its
/// own effort; model-agnostic (genai no-ops it for models that can't reason).
#[component]
fn DefaultReasoningEffortSection() -> Element {
    let tier_models = use_context::<Signal<TierModelsState>>();
    // Empty until the bootstrap fetch resolves — show the server default
    // ("medium") as the highlighted button once loaded.
    let current = tier_models.read().default_reasoning_effort.clone();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Default Reasoning Effort"
            }
            p {
                class: "text-xs text-gray-500",
                "Thinking budget for agents that don't override it. No effect on models without reasoning."
            }
            div {
                class: "flex gap-2",
                for effort in ["off", "low", "medium", "high"] {
                    DefaultReasoningEffortButton { effort: effort.to_string(), current: current.clone() }
                }
            }
        }
    }
}

#[component]
fn DefaultReasoningEffortButton(effort: String, current: String) -> Element {
    let mut tier_models = use_context::<Signal<TierModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut just_saved = use_signal(|| false);

    let label = {
        let mut c = effort.chars();
        match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => effort.clone(),
        }
    };
    let is_current = effort == current;

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50 flex items-center justify-center gap-1",
            class: if is_current { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
            disabled: saving() || is_current,
            onclick: move |_| {
                if saving() { return; }
                saving.set(true);
                tier_models.write().default_reasoning_effort_pending += 1;
                let effort = effort.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let mut ok = false;
                    match api::set_default_reasoning_effort(&effort).await {
                        Ok(()) => match api::fetch_default_reasoning_effort().await {
                            Ok(fresh) => {
                                {
                                    let mut st = tier_models.write();
                                    st.default_reasoning_effort = fresh;
                                    if st.default_reasoning_effort_pending > 0 {
                                        st.default_reasoning_effort_pending -= 1;
                                    }
                                }
                                ok = true;
                            }
                            Err(e) => {
                                {
                                    let mut st = tier_models.write();
                                    if st.default_reasoning_effort_pending > 0 {
                                        st.default_reasoning_effort_pending -= 1;
                                    }
                                }
                                report_api_error(&mut toasts, "Refetch reasoning effort", &e);
                            }
                        },
                        Err(e) => {
                            {
                                let mut st = tier_models.write();
                                if st.default_reasoning_effort_pending > 0 {
                                    st.default_reasoning_effort_pending -= 1;
                                }
                            }
                            report_api_error(&mut toasts, "Set reasoning effort", e);
                        }
                    }
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                    if ok {
                        if let Ok(mut js) = just_saved.try_write() {
                            *js = true;
                        }
                        let mut js = just_saved;
                        wasm_bindgen_futures::spawn_local(async move {
                            gloo_timers::future::TimeoutFuture::new(1500).await;
                            if let Ok(mut s) = js.try_write() {
                                *s = false;
                            }
                        });
                    }
                });
            },
            "{label}"
            if saving() {
                span { class: "inline-block animate-spin", title: "Saving…", "⟳" }
            } else if just_saved() {
                span { title: "Saved", "✓" }
            }
        }
    }
}

// ============================================================================
// Display name rename — for users who landed with the Saturn-side
// `user-<8hex>` fallback (cookie value collided with an existing user/agent
// title at first sign-in) and want a real name.
// ============================================================================

#[component]
fn DisplayNameSection() -> Element {
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut users = use_context::<Signal<UsersState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let mut input = use_signal(|| {
        current_user
            .read()
            .user
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_default()
    });
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    // Track the current user's name in a signal so we can detect external
    // changes (another tab renamed; or the initial /me fetch landed after
    // first render) and reseed the input. Without this, the input freezes
    // on its first value forever.
    let mut seeded_for = use_signal(|| None::<String>);
    let live_name = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.display_name.clone());
    if seeded_for() != live_name {
        if let Some(ref n) = live_name {
            input.set(n.clone());
        }
        seeded_for.set(live_name.clone());
    }

    let mut do_save = move || {
        if saving() {
            return;
        }
        let value = input.read().trim().to_string();
        if value.is_empty() {
            error_msg.set(Some("Pick a name.".into()));
            return;
        }
        let current_name = current_user
            .read()
            .user
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_default();
        if value == current_name {
            // No-op; don't pester the server.
            return;
        }
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match crate::net::api::set_display_name(&value).await {
                Ok(user) => {
                    let new_name = user.display_name.clone();
                    let user_id = user.id.clone();
                    // Mirror into UsersState so anything resolving by id
                    // (sender attribution, asked-questions panel) sees the
                    // new name without a reload. There's no SSE event for
                    // display-name updates today; other users' views go
                    // stale until they refetch /users.
                    if let Ok(mut us) = users.try_write() {
                        us.users.insert(user_id, user.clone());
                    }
                    if let Ok(mut cu) = current_user.try_write() {
                        cu.user = Some(user);
                    }
                    toasts
                        .write()
                        .push(ToastKind::Success, format!("Renamed to {new_name}"));
                }
                Err(e) => {
                    let friendly = friendly_rename_error(&e);
                    if let Ok(mut em) = error_msg.try_write() {
                        *em = Some(friendly);
                    }
                    web_sys::console::warn_1(&format!("set_display_name failed: {e}").into());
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
                "Display Name"
            }
            p {
                class: "text-xs text-gray-500",
                "What other users on this canvas see. Agents may reference you by this name."
            }
            div {
                class: "flex gap-2",
                input {
                    r#type: "text",
                    autocomplete: "off",
                    spellcheck: "false",
                    maxlength: "64",
                    class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold",
                    value: "{input.read()}",
                    oninput: move |evt| input.set(evt.value()),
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

fn friendly_rename_error(err: &crate::net::api::AuthError) -> String {
    use crate::net::api::AuthError;
    match err {
        AuthError::Unauthorized => "Session expired — refresh the page and sign in again.".into(),
        AuthError::InvalidDisplayName(msg) => {
            // Saturn returns the structured error body; surface it verbatim
            // (it's already user-readable per docs/api/http.md). Catches
            // both `invalid_display_name` (400) and `name_collision` (409).
            msg.clone()
        }
        AuthError::Network(_) => "Couldn't save — try again.".into(),
    }
}

/// Inline GitHub octocat logo. Size is in pixels.
#[component]
pub fn GithubLogo(size: i32) -> Element {
    rsx! {
        svg {
            width: "{size}",
            height: "{size}",
            view_box: "0 0 16 16",
            fill: "currentColor",
            class: "flex-shrink-0",
            path {
                d: "M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0 0 16 8c0-4.42-3.58-8-8-8z",
            }
        }
    }
}
