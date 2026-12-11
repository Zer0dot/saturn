use std::collections::HashMap;

use dioxus::prelude::*;

use crate::components::shell::AddProviderModal;
use crate::helpers::errors::report_api_error;
use crate::helpers::format::truncate_text;
use crate::helpers::hooks::{call_if_mounted, use_mounted};
use crate::helpers::provider_catalog::{search_catalog, CatalogAction};
use crate::helpers::provider_models::{key_only, label_for, supports_discovery, PROVIDERS};
use crate::models::{
    builtin_row_visible, placeholder_defaults_for, provider_search_view, wire_transport_label,
    CustomProvider, DiscoveredContextDefaults, GlobalContextConfig, ModelContextOverride,
    ModelContextRow, ModelContextState, ModelsState, PendingBuiltinKeysState, ProviderKeysState,
    ToastKind, ToastState,
};
use crate::net::api;

use super::model_context::ModelRowEditor;

/// Triggers the section's custom-provider refetch. Owned by the section, so a
/// row that unmounted mid-request still refreshes the list behind it.
fn bump(reload: &mut Signal<u32>) {
    if let Ok(mut r) = reload.try_write() {
        *r += 1;
    }
}

/// Providers & Models: one unified section listing every *configured* provider —
/// built-ins with a saved key (or just added, awaiting a key) plus every custom
/// provider. Each expands to its dispatchable models and per-model context
/// limits. Keyless built-ins are hidden; "+ Add provider" reveals the catalog.
#[component]
pub fn ProvidersAndModelsSection() -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let models_registry = use_context::<Signal<ModelsState>>();
    let model_context = use_context::<Signal<ModelContextState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut search = use_signal(String::new);
    // Built-ins added from the catalog but not yet keyed. App-lifetime context so
    // light-dismissing Settings mid-add doesn't drop the row.
    let mut pending_builtins = use_context::<Signal<PendingBuiltinKeysState>>();
    let mut show_catalog = use_signal(|| false);
    // Provider shown in the inspector; falls back to the first listed row.
    let mut selected = use_signal(|| None::<String>);
    // Prefill for the custom create flow; None = flow closed.
    let mut add_prefill = use_signal(|| None::<(String, String)>);

    // Custom providers: lazy-fetched, refetched on mutation.
    let mut custom = use_signal(Vec::<CustomProvider>::new);
    let mut custom_loaded = use_signal(|| false);
    let reload = use_signal(|| 0u32);
    use_effect(move || {
        let _ = reload();
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_custom_providers().await {
                Ok(list) => {
                    if let Ok(mut c) = custom.try_write() {
                        *c = list;
                    }
                }
                Err(e) => report_api_error(&mut toasts, "Fetch custom providers", &e),
            }
            if let Ok(mut l) = custom_loaded.try_write() {
                *l = true;
            }
        });
    });

    // Absent on the hosted build, where the routes 404 — the catalog then
    // offers no subscription sign-in at all.
    let codex = super::codex_sign_in::use_codex_status(reload);
    let codex_status_revision = use_context::<Signal<crate::models::CodexStatusRequestRevision>>();
    let codex_waiting = use_signal(|| false);
    // Pasted `localhost:1455` address, for a browser that isn't on the host.
    let mut codex_redirect = use_signal(String::new);
    let claude_revision = use_context::<Signal<crate::models::ClaudeStatusRequestRevision>>();
    let claude_busy = use_signal(|| false);
    let mut claude_url = use_signal(|| None::<String>);
    let mut claude_code = use_signal(String::new);
    let mut observed_claude_epoch = use_signal(|| claude_revision.read().invalidation_epoch());
    use_effect(move || {
        let epoch = claude_revision.read().invalidation_epoch();
        if epoch != observed_claude_epoch() {
            observed_claude_epoch.set(epoch);
            claude_code.set(String::new());
            claude_url.set(None);
        }
    });
    let claude_pending = claude.read().as_ref().is_some_and(|s| s.pending_login);
    let codex_pending = codex.read().as_ref().is_some_and(|s| s.pending_login);
    let codex_flow = codex_waiting() || codex_pending;
    let claude_flow = claude_url.read().is_some() || claude_pending;

    // Custom ids known when a create flow opened; the first id outside it is
    // the provider just created, and gets selected once the refetch lands.
    let mut known_custom = use_signal(|| None::<Vec<String>>);
    // Subscription whose sign-in just ended; its row is selected once listed.
    let mut want_managed = use_signal(|| None::<&'static str>);
    // A sign-in that starts takes the selection (its temporary row holds the
    // completion step); one that ends hands it to the subscription's row.
    let mut flow_seen = use_signal(|| (false, false));
    use_effect(move || {
        let codex_on = codex_waiting() || codex.read().as_ref().is_some_and(|s| s.pending_login);
        let claude_on =
            claude_url.read().is_some() || claude.read().as_ref().is_some_and(|s| s.pending_login);
        let (codex_was, claude_was) = *flow_seen.peek();
        if (codex_on, claude_on) == (codex_was, claude_was) {
            return;
        }
        flow_seen.set((codex_on, claude_on));
        if codex_on && !codex_was {
            want_managed.set(None);
            selected.set(Some(SIGN_IN_CODEX.to_string()));
        } else if claude_on && !claude_was {
            want_managed.set(None);
            selected.set(Some(SIGN_IN_CLAUDE.to_string()));
        } else if codex_was && !codex_on {
            want_managed.set(Some("codex"));
        } else if claude_was && !claude_on {
            want_managed.set(Some("claude"));
        }
    });
    use_effect(move || {
        let list = custom.read();
        if let Some(kind) = want_managed() {
            if let Some(p) = list.iter().find(|p| p.managed_by.as_deref() == Some(kind)) {
                selected.set(Some(custom_key(&p.id)));
                want_managed.set(None);
            }
        }
        let fresh = known_custom.read().as_ref().and_then(|known| {
            list.iter()
                .find(|p| !known.contains(&p.id))
                .map(|p| custom_key(&p.id))
        });
        if let Some(key) = fresh {
            selected.set(Some(key));
            known_custom.set(None);
        }
    });

    let summary = provider_keys.read().summary.clone();
    let grouped = models_registry.read().model_context_rows_by_provider();
    let (overrides, global, discovered) = {
        let st = model_context.read();
        (
            st.overrides.clone(),
            st.global.clone(),
            st.discovered.clone(),
        )
    };
    let query = search.read().clone();
    let pending: Vec<&'static str> = pending_builtins.read().ids().to_vec();

    let mut builtin_views: Vec<ProviderView> = Vec::new();
    for p in PROVIDERS {
        let has_key = summary.get(p.id);
        let is_pending = pending.contains(&p.id);
        if !builtin_row_visible(has_key, is_pending) {
            continue;
        }
        let rows = grouped
            .iter()
            .find(|(pid, _)| pid == p.id)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if let Some((shown, force_open)) = provider_search_view(&rows, p.label, &query) {
            builtin_views.push(ProviderView {
                id: p.id,
                label: p.label,
                has_key,
                rows: shown,
                force_open,
            });
        }
    }

    let custom_list = custom.read().clone();
    let mut custom_views: Vec<CustomView> = Vec::new();
    for provider in &custom_list {
        // Registry groups custom rows by provider id; fall back to display_name
        // for older key-less payloads.
        let rows = grouped
            .iter()
            .find(|(g, _)| g == &provider.id)
            .or_else(|| grouped.iter().find(|(g, _)| g == &provider.display_name))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if let Some((shown, force_open)) =
            provider_search_view(&rows, &provider.display_name, &query)
        {
            custom_views.push(CustomView {
                provider: provider.clone(),
                rows: shown,
                force_open,
            });
        }
    }

    let has_query = !query.trim().is_empty();
    let nothing_configured =
        builtin_views.is_empty() && custom_views.is_empty() && custom_loaded() && !has_query;
    let no_matches = builtin_views.is_empty() && custom_views.is_empty() && has_query;

    // List entries: (selection key, label, honest stored-key status).
    let mut entries: Vec<(String, String, String, String)> = Vec::new();
    for view in &builtin_views {
        let status = if view.has_key { "Key set" } else { "Needs key" };
        entries.push((
            builtin_key(view.id),
            builtin_key(view.id),
            view.label.to_string(),
            status.into(),
        ));
    }
    for view in &custom_views {
        let kind = if view.provider.managed_by.is_some() {
            "Subscription"
        } else {
            "Custom"
        };
        let key = if view.provider.has_key {
            "key set"
        } else {
            "needs key"
        };
        entries.push((
            custom_key(&view.provider.id),
            custom_key(&view.provider.id),
            view.provider.display_name.clone(),
            format!("{kind} · {key}"),
        ));
    }
    // A sign-in in progress is its own temporary row, listed even under a
    // search so its completion step can never be filtered out of reach.
    if codex_flow {
        entries.push((
            SIGN_IN_CODEX.to_string(),
            SIGN_IN_CODEX.to_string(),
            "ChatGPT sign-in".to_string(),
            "Sign-in in progress".to_string(),
        ));
    }
    if claude_flow {
        entries.push((
            SIGN_IN_CLAUDE.to_string(),
            SIGN_IN_CLAUDE.to_string(),
            "Sign-in in progress".to_string(),
        ));
    }
    let keys: Vec<String> = entries.iter().map(|entry| entry.0.clone()).collect();
    let current = effective_selection(&keys, selected.read().as_deref()).map(str::to_string);
    let is_current = |key: &str| current.as_deref() == Some(key);
    let codex_flow_active = is_current(SIGN_IN_CODEX);
    let claude_flow_active = is_current(SIGN_IN_CLAUDE);
    // Every listed provider keeps its inspector mounted; only the selected
    // one is shown. Key drafts and in-flight saves survive switching.
    let shown_builtin: Vec<(bool, ProviderView)> = builtin_views
        .into_iter()
        .map(|view| (is_current(&builtin_key(view.id)), view))
        .collect();
    let shown_custom: Vec<(bool, CustomView)> = custom_views
        .into_iter()
        .map(|view| (is_current(&custom_key(&view.provider.id)), view))
        .collect();
    let known_ids: Vec<String> = custom.read().iter().map(|p| p.id.clone()).collect();

    rsx! {
        div {
            class: "sl-section",
            div {
                class: "sl-section-head",
                h3 { class: "sl-section-title", "Providers" }
                button {
                    class: "sl-action",
                    r#type: "button",
                    onclick: move |_| show_catalog.set(true),
                    "+ Add provider"
                }
            }
            p {
                class: "sl-note",
                if nothing_configured {
                    "Saturn calls LLMs with your keys — encrypted at rest, never echoed."
                } else {
                    "Saturn calls LLMs with your keys — encrypted at rest, never echoed. Select a provider for its usable models and per-model context limits."
                }
            }
            if !nothing_configured {
                input {
                    class: "text-xs px-2 py-1.5 focus:outline-none",
                    r#type: "text",
                    aria_label: "Search providers and models",
                    placeholder: "Search providers & models…",
                    value: "{query}",
                    oninput: move |evt| search.set(evt.value()),
                }
            }
            if nothing_configured {
                p { class: "sl-note", "No providers configured yet. Add one to dispatch agents to its models." }
            }
            if no_matches {
                p { class: "sl-note", "No models match \"{query}\"." }
            }
            if !entries.is_empty() {
                div {
                    class: "sl-split",
                    div {
                        class: "sl-split-list",
                        ul {
                            aria_label: "Configured providers",
                            for (key, pick, label, status) in entries {
                                li {
                                    key: "{key}",
                                    button {
                                        class: "sl-split-item",
                                        r#type: "button",
                                        aria_current: if current.as_deref() == Some(key.as_str()) { "true" } else { "false" },
                                        onclick: move |_| selected.set(Some(pick.clone())),
                                        b { "{label}" }
                                        small { "{status}" }
                                    }
                                }
                            }
                        }
                    }
                    // Keyed per provider and never shared: a half-typed key
                    // stays in its own provider's hidden inspector.
                    for (active, view) in shown_builtin {
                        div {
                            key: "builtin:{view.id}",
                            class: "sl-inspector-slot",
                            "data-active": if active { "true" } else { "false" },
                            ProviderRow {
                                provider_id: view.id,
                                provider_label: view.label,
                                has_key: view.has_key,
                                rows: view.rows,
                                force_open: view.force_open,
                                overrides: overrides.clone(),
                                global: global.clone(),
                                discovered: discovered.clone(),
                                on_removed: move |id: &'static str| {
                                    pending_builtins.write().remove(id);
                                },
                            }
                        }
                    }
                    for (active, view) in shown_custom {
                        div {
                            key: "custom:{view.provider.id}",
                            class: "sl-inspector-slot",
                            "data-active": if active { "true" } else { "false" },
                            CustomProviderRow {
                                provider: view.provider.clone(),
                                rows: view.rows,
                                force_open: view.force_open,
                                overrides: overrides.clone(),
                                global: global.clone(),
                                discovered: discovered.clone(),
                                codex_status: codex,
                                codex_status_revision,
                                codex_waiting,
                                claude_status: claude,
                                claude_revision,
                                claude_busy,
                                claude_url,
                                claude_code,
                                reload,
                            }
                        }
                    }
                    if codex_flow {
                        div {
                            class: "sl-inspector-slot",
                            "data-active": if codex_flow_active { "true" } else { "false" },
                            div {
                                class: "sl-inspector",
                                div {
                                    class: "sl-inspector-head",
                                    h4 { "ChatGPT sign-in" }
                                    span { class: "sl-pill", "In progress" }
                                }
                                div {
                                    class: "sl-flow",
                                    p {
                                        class: "text-[11px] text-mute",
                                        "Finishing ChatGPT sign-in in the other tab… Not on the same machine as Saturn? Paste the address that tab ended up on."
                                    }
                                    div {
                                        class: "flex flex-wrap gap-1.5 min-w-0",
                                        input {
                                            class: "flex-1 min-w-0 bg-gray-900 border border-gray-700 text-cream text-xs rounded px-2 py-1 focus:outline-none focus:border-gold",
                                            r#type: "text",
                                            aria_label: "ChatGPT sign-in callback address",
                                            placeholder: "http://localhost:1455/auth/callback?code=…&state=…",
                                            value: "{codex_redirect}",
                                            oninput: move |evt| codex_redirect.set(evt.value()),
                                        }
                                        button {
                                            class: "text-xs px-2 py-1 rounded bg-gold hover:bg-amber text-bg disabled:opacity-50",
                                            disabled: codex_redirect.read().trim().is_empty(),
                                            onclick: move |_| {
                                                let url = codex_redirect.read().trim().to_string();
                                                super::codex_sign_in::complete_sign_in(url, codex_redirect, codex_waiting, reload, toasts);
                                            },
                                            "Complete"
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if claude_flow {
                        div {
                            class: "sl-inspector-slot",
                            "data-active": if claude_flow_active { "true" } else { "false" },
                            div {
                                class: "sl-inspector",
                                div {
                                    class: "sl-inspector-head",
                                    span { class: "sl-pill", "In progress" }
                                }
                                div { class: "sl-flow",
                                    strong { class: "text-xs text-cream", "Claude" }
                                    if let Some(url) = claude_url.read().clone() {
                                        a { class: "text-xs text-gold", href: "{url}", target: "_blank", rel: "noopener noreferrer", "Open Claude authorization" }
                                    }
                                    p { class: "text-[11px] text-mute", "Copy the displayed code#state after authorization. Paste the code, not a callback URL." }
                                    input { r#type: "password", autocomplete: "off", aria_label: "Claude authorization code", placeholder: "code#state", value: "{claude_code}", disabled: claude_busy(), oninput: move |event| claude_code.set(event.value()) }
                                }
                            }
                        }
                    }
                }
            }
            if show_catalog() {
                ProviderCatalogDialog {
                    configured: PROVIDERS
                        .iter()
                        .filter(|p| summary.get(p.id) || pending.contains(&p.id))
                        .map(|p| p.id)
                        .collect::<Vec<_>>(),
                    custom_names: custom_list
                        .iter()
                        .map(|c| c.display_name.clone())
                        .collect::<Vec<_>>(),
                    oauth: {
                        let mut offers = codex.read().as_ref().map(|s| vec![("Codex", codex_catalog_configured(s))]).unwrap_or_default();
                        if let Some(status) = claude.read().as_ref() { offers.push(("Claude", status.connected && !status.needs_relogin)); }
                        offers
                    },
                    on_close: move |_| show_catalog.set(false),
                    on_pick_builtin: move |id: &'static str| {
                        show_catalog.set(false);
                        pending_builtins.write().add(id);
                        // Land on the new row's key entry; a leftover search
                        // must not filter the row just added out of the list.
                        search.set(String::new());
                        selected.set(Some(builtin_key(id)));
                    },
                    on_pick_custom: move |(name, url): (String, String)| {
                        show_catalog.set(false);
                        search.set(String::new());
                        known_custom.set(Some(known_ids.clone()));
                        add_prefill.set(Some((name, url)));
                    },
                    on_pick_oauth: move |label: String| {
                        show_catalog.set(false);
                        search.set(String::new());
                        if label == "Claude" {
                            return;
                        }
                        super::codex_sign_in::start_sign_in(
                            codex,
                            codex_status_revision,
                            codex_waiting,
                            reload,
                            toasts,
                        );
                    },
                }
            }
            if let Some((name, url)) = add_prefill.read().clone() {
                AddProviderModal {
                    prefill_name: name,
                    prefill_url: url,
                    reload,
                    on_close: move |_| {
                        // Cancelled: nothing new to select.
                        known_custom.set(None);
                        add_prefill.set(None);
                    },
                    // Saved: the snapshot stays until the refetch lists the
                    // new provider, which then gets selected.
                    on_saved: move |_| add_prefill.set(None),
                }
            }
        }
    }
}

/// Selection keys are namespaced so a custom provider id can never collide
/// with a built-in provider id.
fn builtin_key(id: &str) -> String {
    format!("builtin:{id}")
}

fn custom_key(id: &str) -> String {
    format!("custom:{id}")
}

/// Temporary rows for a subscription sign-in that is still in progress.
const SIGN_IN_CODEX: &str = "signin:codex";
const SIGN_IN_CLAUDE: &str = "signin:claude";

/// The provider the inspector shows: the user's pick while it is still
/// listed (search or removal can drop it), otherwise the first listed row.
fn effective_selection<'a>(keys: &'a [String], selected: Option<&str>) -> Option<&'a str> {
    selected
        .and_then(|want| keys.iter().find(|key| key.as_str() == want))
        .or_else(|| keys.first())
        .map(String::as_str)
}

struct ProviderView {
    id: &'static str,
    label: &'static str,
    has_key: bool,
    rows: Vec<ModelContextRow>,
    force_open: bool,
}

struct CustomView {
    provider: CustomProvider,
    rows: Vec<ModelContextRow>,
    force_open: bool,
}

#[component]
fn ProviderRow(
    provider_id: &'static str,
    provider_label: &'static str,
    has_key: bool,
    rows: Vec<ModelContextRow>,
    force_open: bool,
    overrides: HashMap<String, ModelContextOverride>,
    global: GlobalContextConfig,
    discovered: HashMap<String, DiscoveredContextDefaults>,
    on_removed: EventHandler<&'static str>,
) -> Element {
    // Reveals the key-entry input for a keyed provider (zero-downtime rotation).
    let mut show_update = use_signal(|| false);
    let model_count = rows.len();

    rsx! {
        div {
            class: "sl-inspector",
            div {
                class: "sl-inspector-head",
                h4 { "{provider_label}" }
                if has_key {
                    span { class: "sl-pill", "data-state": "set", title: "A key is stored; it is not tested here", "Key set" }
                } else {
                    span { class: "sl-pill", "Needs key" }
                    // Pending keyless built-in: let the user drop it back to the catalog.
                    button {
                        class: "sl-action sl-action-quiet",
                        r#type: "button",
                        onclick: move |_| on_removed.call(provider_id),
                        "Cancel"
                    }
                }
            }
            if !has_key {
                ProviderKeyInput { provider_id, provider_label }
            } else {
                if key_only(provider_id) {
                    p { class: "sl-note", "Scores auto-mode tool approvals (Settings → Tool approval); serves no models." }
                } else {
                    // Per-model context overrides live with the provider's models.
                    div {
                        class: "sl-models",
                        div {
                            class: "sl-models-head",
                            h5 { "Models" }
                            span { class: "sl-note", "{model_count}" }
                        }
                        if rows.is_empty() {
                            p { class: "sl-note", "No usable models from this provider yet." }
                        } else {
                            ModelsOverrides { rows, overrides, global, discovered }
                        }
                    }
                }
                if show_update() {
                    ProviderKeyInput {
                        provider_id,
                        provider_label,
                        on_saved: move |_| show_update.set(false),
                    }
                }
                // A search lists filtered models only — hide the key actions
                // so they can't read as a result.
                if !force_open {
                    div {
                        class: "sl-actions",
                        if supports_discovery(provider_id) {
                            DiscoverModelsButton { provider_id }
                        }
                        button {
                            class: "sl-action sl-action-quiet",
                            r#type: "button",
                            onclick: move |_| show_update.toggle(),
                            if show_update() { "Cancel update" } else { "Update key" }
                        }
                        KeyRemoveRow { provider_id, provider_label, on_removed }
                    }
                }
            }
        }
    }
}

/// The model whose override editor shows: the pick, while it is still one of
/// the provider's eligible rows. A pick that was removed or filtered out by a
/// search falls back to none rather than pointing at a hidden editor.
fn effective_model_selection<'a>(
    rows: &'a [ModelContextRow],
    picked: Option<&str>,
) -> Option<&'a str> {
    let picked = picked?;
    rows.iter()
        .map(|r| r.key.as_str())
        .find(|key| *key == picked)
}

/// The provider's single Models dropdown for per-model context overrides.
/// Lives inside the provider's Models box. One select lists every eligible
/// model; picking one shows its editor immediately, and the empty option (or
/// Close) hides it. Every editor stays mounted and keyed, so a draft or an
/// in-flight save survives switching models.
#[component]
fn ModelsOverrides(
    rows: Vec<ModelContextRow>,
    overrides: HashMap<String, ModelContextOverride>,
    global: GlobalContextConfig,
    discovered: HashMap<String, DiscoveredContextDefaults>,
) -> Element {
    let mut picked = use_signal(|| None::<String>);
    let picked_now = picked.read().clone();
    let selected = effective_model_selection(&rows, picked_now.as_deref()).map(str::to_string);
    let select_value = selected.clone().unwrap_or_default();

    rsx! {
        div {
            class: "sl-model-overrides",
            div {
                class: "sl-field",
                span { class: "sl-label", "Context limits" }
                div {
                    class: "sl-model-overrides-pick",
                    select {
                        class: "sl-model-overrides-select",
                        aria_label: "Model to override",
                        value: "{select_value}",
                        onchange: move |evt| {
                            let value = evt.value();
                            picked.set((!value.is_empty()).then_some(value));
                        },
                        option { value: "", selected: selected.is_none(), "Choose a model…" }
                        for row in rows.iter() {
                            option {
                                key: "{row.key}",
                                value: "{row.key}",
                                selected: selected.as_deref() == Some(row.key.as_str()),
                                if overrides.contains_key(&row.key) {
                                    "{row.concrete_id} (override)"
                                } else {
                                    "{row.concrete_id}"
                                }
                            }
                        }
                    }
                    if selected.is_some() {
                        button {
                            class: "sl-action sl-action-quiet sl-model-overrides-close",
                            r#type: "button",
                            onclick: move |_| picked.set(None),
                            "Close"
                        }
                    }
                }
            }
            for row in rows.iter() {
                ModelRowEditor {
                    key: "{row.key}",
                    model_key: row.key.clone(),
                    concrete_id: row.concrete_id.clone(),
                    current: overrides.get(&row.key).cloned(),
                    global: placeholder_defaults_for(&global, discovered.get(&row.key), overrides.get(&row.key).and_then(|o| o.max_tokens)),
                    active: selected.as_deref() == Some(row.key.as_str()),
                }
            }
        }
    }
}

/// A healthy connected account is already configured. A latched credential
/// is deliberately selectable again so the existing in-place sign-in flow is
/// available as Reconnect without destructive logout/unpin.
fn codex_catalog_configured(status: &crate::models::CodexStatus) -> bool {
    status.connected && !status.needs_relogin
}

/// Retire manual-refresh progress when the authoritative shared status stops
/// being authenticated. The status read deliberately lives inside the effect,
/// making invalidation a Dioxus dependency for an already-mounted row.
fn use_refresh_progress_guard<S: crate::models::SignInStatus + 'static>(
    status: Signal<Option<S>>,
    mut refreshing_models: Signal<bool>,
    enabled: bool,
) {
    use_effect(move || {
        if !enabled {
            return;
        }
        let authenticated = status.read().as_ref().is_some_and(S::is_authenticated);
        if !authenticated && refreshing_models() {
            refreshing_models.set(false);
        }
    });
}

/// Custom-provider row: its own key (URL + Remove), model-chip management, and
/// per-model context editors — the full custom-provider surface in one place.
#[component]
fn CustomProviderRow(
    provider: CustomProvider,
    rows: Vec<ModelContextRow>,
    force_open: bool,
    overrides: HashMap<String, ModelContextOverride>,
    global: GlobalContextConfig,
    discovered: HashMap<String, DiscoveredContextDefaults>,
    codex_status: Signal<Option<crate::models::CodexStatus>>,
    codex_status_revision: Signal<crate::models::CodexStatusRequestRevision>,
    codex_waiting: Signal<bool>,
    claude_status: Signal<Option<crate::models::ClaudeStatus>>,
    claude_revision: Signal<crate::models::ClaudeStatusRequestRevision>,
    claude_busy: Signal<bool>,
    claude_url: Signal<Option<String>>,
    claude_code: Signal<String>,
    mut reload: Signal<u32>,
) -> Element {
    let mut removing = use_signal(|| false);
    let mut show_update = use_signal(|| false);
    let (codex_connected, codex_needs_relogin) = codex_status
        .read()
        .as_ref()
        .map(|s| {
            (
                s.connected && !s.needs_relogin,
                s.connected && s.needs_relogin,
            )
        })
        .unwrap_or((false, false));
    let refreshing_models = use_signal(|| false);
    // An authoritative background 400/401 can invalidate auth while this row
    // is mounted (even while its own request is in flight). Retire stale
    // progress as soon as the shared status closes authenticated actions; the
    // request completion still uses try_write, so an unmounted row is safe.
    use_refresh_progress_guard(
        codex_status,
        refreshing_models,
        provider.managed_by.as_deref() == Some("codex"),
    );
    let mut toasts = use_context::<Signal<ToastState>>();
    let managed = provider.managed_by.is_some();
    let managed_claude = provider.managed_by.as_deref() == Some("claude");
    let (claude_connected, claude_relogin) = claude_status
        .read()
        .as_ref()
        .map(|s| (s.connected && !s.needs_relogin, s.needs_relogin))
        .unwrap_or_default();
    use_refresh_progress_guard(claude_status, refreshing_models, managed_claude);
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
                    bump(&mut reload);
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
            class: "sl-inspector",
            div {
                class: "sl-inspector-head",
                h4 { "{provider.display_name}" }
                if provider.has_key {
                    span { class: "sl-pill", "data-state": "set", title: "A key is stored; it is not tested here", "Key set" }
                } else {
                    span { class: "sl-pill", "Needs key" }
                }
                span {
                    class: "sl-pill",
                    if managed { "Subscription" } else { "Custom" }
                }
            }
            div {
                class: "flex flex-col gap-0.5 min-w-0",
                span {
                    class: "sl-note truncate min-w-0",
                    title: "{provider.base_url}",
                    "{truncate_text(&provider.base_url, 40)}"
                }
                if let Some(transport) = wire_transport_label(&provider.wire_protocol) {
                    span {
                        class: "sl-note",
                        title: "Relative to the base URL above",
                        "Transport: {transport}"
                    }
                }
            }
            // Attached models and their per-model context overrides, together.
            div {
                class: "sl-models",
                div {
                    class: "sl-models-head",
                    h5 { "Models" }
                }
                // A search lists filtered context editors only — hide chips,
                // add-model, and key actions so none can read as a search
                // result (matches ProviderRow).
                if !force_open {
                    if provider.models.is_empty() {
                        span { class: "text-[11px] text-amber-400/70", "No models attached yet — add one by id below." }
                    } else {
                        span { class: "sl-note", "Attached models" }
                        div {
                            class: "flex flex-wrap gap-1",
                            for m in provider.models.iter() {
                                CustomModelChip {
                                    key: "{m.id}",
                                    model_pk: m.id.clone(),
                                    label: m.display_label.clone(),
                                    reload,
                                }
                            }
                        }
                    }
                    AddCustomModelRow {
                        provider_id: provider.id.clone(),
                        reload,
                    }
                }
                if !rows.is_empty() {
                    ModelsOverrides { rows, overrides, global, discovered }
                }
            }
            if !force_open {
                        // An OAuth-owned row has no key to paste and no models
                        // to curate; the sign-in owns both, so Disconnect is
                        // the only action — the others answer 409 anyway.
                        if managed_claude {
                            div { class: "sl-actions", style: "flex-direction:column;align-items:flex-start;",
                                if claude_connected {
                                } else if claude_relogin {
                                }
                            }
                        } else if managed {
                            div {
                                class: "sl-actions",
                                if codex_connected {
                                    button {
                                        class: "sl-action sl-action-quiet",
                                        r#type: "button",
                                        disabled: refreshing_models(),
                                        onclick: move |_| super::codex_sign_in::refresh_models(
                                            refreshing_models,
                                            reload,
                                            toasts,
                                        ),
                                        if refreshing_models() { "Refreshing…" } else { "Refresh models" }
                                    }
                                } else if codex_needs_relogin {
                                    button {
                                        class: "sl-action",
                                        r#type: "button",
                                        disabled: codex_waiting(),
                                        onclick: move |_| super::codex_sign_in::start_sign_in(
                                            codex_status,
                                            codex_status_revision,
                                            codex_waiting,
                                            reload,
                                            toasts,
                                        ),
                                        if codex_waiting() { "Reconnecting…" } else { "Reconnect" }
                                    }
                                }
                                button {
                                    class: "sl-action sl-action-danger",
                                    r#type: "button",
                                    onclick: move |_| super::codex_sign_in::disconnect(reload, toasts),
                                    "Disconnect"
                                }
                            }
                        } else {
                            if show_update() {
                                CustomKeyUpdateRow {
                                    provider: provider.clone(),
                                    on_saved: move |_| show_update.set(false),
                                }
                            }
                            div {
                                class: "sl-actions",
                                button {
                                    class: "sl-action sl-action-quiet",
                                    r#type: "button",
                                    onclick: move |_| show_update.toggle(),
                                    if show_update() { "Cancel update" } else { "Update key" }
                                }
                                button {
                                    class: "sl-action sl-action-danger",
                                    r#type: "button",
                                    disabled: removing(),
                                    onclick: on_remove,
                                    if removing() { "Removing…" } else { "Remove provider" }
                                }
                            }
                        }
            }
        }
    }
}

#[component]
fn CustomModelChip(model_pk: String, label: String, mut reload: Signal<u32>) -> Element {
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
                Ok(()) => bump(&mut reload),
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

/// Inline key rotation for a custom provider — PUTs the new key with the
/// existing metadata so the attached model list survives (no delete-recreate).
#[component]
fn CustomKeyUpdateRow(provider: CustomProvider, on_saved: EventHandler<()>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut key_input = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mounted = use_mounted();
    let prop_provider = provider;
    let mut provider = use_signal(|| prop_provider.clone());
    // Component reuse: resync the stashed copy on prop change, or a rotation
    // mid-edit PUTs the pre-reload base_url/wire_protocol back.
    if *provider.peek() != prop_provider {
        provider.set(prop_provider);
    }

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
        let p = provider.peek().clone();
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::update_custom_provider_key(
                &p.id,
                &p.display_name,
                &p.base_url,
                &p.wire_protocol,
                &value,
            )
            .await
            {
                Ok(()) => {
                    if let Ok(mut k) = key_input.try_write() {
                        *k = String::new();
                    }
                    toasts.write().push(
                        ToastKind::Success,
                        format!("“{}” key updated", p.display_name),
                    );
                    call_if_mounted(&mounted, on_saved, ());
                }
                Err(e) => {
                    let friendly = friendly_byok_error(&e);
                    match error_msg.try_write() {
                        Ok(mut em) => *em = Some(friendly),
                        // Form is gone — a failed save must not be silent.
                        Err(_) => toasts.write().push(
                            ToastKind::Error,
                            format!("“{}” key: {friendly}", p.display_name),
                        ),
                    }
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };
    let mut do_save_click = do_save.clone();

    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            div {
                class: "flex gap-2",
                input {
                    r#type: "password",
                    autocomplete: "off",
                    spellcheck: "false",
                    placeholder: "Paste new key…",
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
                    onclick: move |_| do_save_click(),
                    if saving() { "Saving…" } else { "Save" }
                }
            }
            if let Some(ref err) = *error_msg.read() {
                p { class: "text-xs text-red-400", "{err}" }
            }
        }
    }
}

/// Inline "add model by id" for an expanded custom provider — attaches a model
/// without the delete-and-recreate round trip. Label defaults to the id.
#[component]
fn AddCustomModelRow(provider_id: String, mut reload: Signal<u32>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut model_id = use_signal(String::new);
    let mut adding = use_signal(|| false);
    // Stash the id in a signal so both handlers can share one Copy closure.
    let provider_id = use_signal(|| provider_id);

    let mut do_add = move || {
        if adding() {
            return;
        }
        let id = model_id.read().trim().to_string();
        if id.is_empty() {
            return;
        }
        adding.set(true);
        let pid = provider_id.peek().clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::add_custom_model(&pid, &id, &id).await {
                Ok(_) => {
                    if let Ok(mut m) = model_id.try_write() {
                        *m = String::new();
                    }
                    bump(&mut reload);
                }
                Err(e) => report_api_error(&mut toasts, "Add custom model", &e),
            }
            if let Ok(mut a) = adding.try_write() {
                *a = false;
            }
        });
    };

    rsx! {
        div {
            class: "flex gap-2",
            input {
                r#type: "text",
                autocomplete: "off",
                spellcheck: "false",
                placeholder: "Add model by id…",
                class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-[11px] rounded px-2 py-1 font-mono focus:outline-none focus:border-gold",
                value: "{model_id.read()}",
                oninput: move |e| model_id.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key() == Key::Enter {
                        e.prevent_default();
                        do_add();
                    }
                },
            }
            button {
                class: "text-[11px] px-2 py-1 rounded border border-gray-700 text-mute hover:text-cream hover:border-gray-600 disabled:opacity-50 flex-shrink-0",
                disabled: adding(),
                onclick: move |_| do_add(),
                if adding() { "Adding…" } else { "Add" }
            }
        }
    }
}

/// Searchable add-provider catalog: built-ins add a key row; presets and the
/// manual option open the custom create flow prefilled.
#[component]
fn ProviderCatalogDialog(
    configured: Vec<&'static str>,
    custom_names: Vec<String>,
    oauth: Vec<(&'static str, bool)>,
    on_close: EventHandler<()>,
    on_pick_builtin: EventHandler<&'static str>,
    on_pick_custom: EventHandler<(String, String)>,
    on_pick_oauth: EventHandler<String>,
) -> Element {
    use crate::components::shell::ModalBackdrop;

    let mut query = use_signal(String::new);
    let custom_refs: Vec<&str> = custom_names.iter().map(String::as_str).collect();
    let entries = search_catalog(&query.read(), &configured, &custom_refs, &oauth);

    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: "fixed inset-0 bg-black/50 z-[60] flex items-center justify-center".to_string(),
            div {
                class: "relative shadow-2xl w-[420px] max-h-[80vh] flex flex-col",
                style: "background-color: rgba(20,26,36,0.92); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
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
                            "ADD PROVIDER"
                        }
                    }
                    button {
                        class: "text-mute hover:text-cream text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }
                div {
                    class: "p-4 flex flex-col gap-2",
                    input {
                        class: "w-full bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold",
                        r#type: "text",
                        placeholder: "Search providers…",
                        value: "{query.read()}",
                        oninput: move |e| query.set(e.value()),
                    }
                    div {
                        class: "flex flex-col gap-1 overflow-y-auto max-h-[52vh]",
                        if entries.is_empty() {
                            p { class: "text-[11px] text-mute", "No providers match." }
                        }
                        for entry in entries {
                            button {
                                key: "{entry.label}",
                                class: if entry.configured {
                                    "flex items-center justify-between gap-2 text-left px-2 py-1.5 rounded border border-gray-800 opacity-50 cursor-default"
                                } else {
                                    "flex items-center justify-between gap-2 text-left px-2 py-1.5 rounded border border-gray-800 hover:border-gold/50 hover:bg-gray-800/40"
                                },
                                disabled: entry.configured,
                                onclick: {
                                    let action = entry.action.clone();
                                    let label = entry.label;
                                    move |_| match &action {
                                        CatalogAction::Builtin { id } => on_pick_builtin.call(id),
                                        CatalogAction::Preset { name, base_url } => {
                                            on_pick_custom.call((name.to_string(), base_url.to_string()))
                                        }
                                        CatalogAction::Custom => on_pick_custom.call((String::new(), String::new())),
                                        CatalogAction::OAuth => on_pick_oauth.call(label.to_string()),
                                    }
                                },
                                span { class: "text-xs text-cream truncate", "{entry.label}" }
                                span {
                                    class: "text-[10px] text-mute flex-shrink-0",
                                    if entry.configured { "Added" } else { "{entry.action.tag()}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// "View all models": synchronous discovery rerun for a keyed provider. The
/// row's model list refreshes itself via the `models.updated` SSE refetch.
#[component]
fn DiscoverModelsButton(provider_id: &'static str) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut running = use_signal(|| false);

    let on_click = move |_| {
        if running() {
            return;
        }
        running.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::discover_provider_models(provider_id).await {
                Ok(true) => toasts.write().push(
                    ToastKind::Success,
                    format!("{} model list refreshed", label_for(provider_id)),
                ),
                Ok(false) => toasts.write().push(
                    ToastKind::Info,
                    format!("{} models already up to date", label_for(provider_id)),
                ),
                Err(e) => report_api_error(&mut toasts, "Discover models", &e),
            }
            if let Ok(mut r) = running.try_write() {
                *r = false;
            }
        });
    };

    rsx! {
        button {
            class: "text-[11px] px-2 py-0.5 rounded text-mute hover:text-cream hover:bg-gray-800/60 disabled:opacity-50",
            disabled: running(),
            onclick: on_click,
            if running() { "Discovering…" } else { "View all models" }
        }
    }
}

/// Destructive key removal, shown in a provider's expanded action row so the
/// header stays a clean scan line of dot + `key ••••`.
#[component]
fn KeyRemoveRow(
    provider_id: &'static str,
    provider_label: &'static str,
    on_removed: EventHandler<&'static str>,
) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut removing = use_signal(|| false);
    let mounted = use_mounted();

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
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_provider_key(provider_id).await {
                Ok(()) => {
                    toasts
                        .write()
                        .push(ToastKind::Info, format!("{provider_label} key removed"));
                    call_if_mounted(&mounted, on_removed, provider_id);
                }
                Err(e) => report_api_error(&mut toasts, "Remove provider key", e),
            }
            if let Ok(mut r) = removing.try_write() {
                *r = false;
            }
        });
    };

    rsx! {
        button {
            class: "text-[11px] px-2 py-0.5 rounded text-rose-300 hover:text-rose-200 hover:bg-rose-900/40 disabled:opacity-50",
            disabled: removing(),
            onclick: on_remove,
            if removing() { "Removing…" } else { "Remove key" }
        }
    }
}

#[component]
fn ProviderKeyInput(
    provider_id: &'static str,
    provider_label: &'static str,
    #[props(default)] on_saved: Option<EventHandler<()>>,
) -> Element {
    let mut provider_keys = use_context::<Signal<ProviderKeysState>>();
    let mut pending_builtins = use_context::<Signal<PendingBuiltinKeysState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut key_input = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mounted = use_mounted();

    let mut do_save = move || {
        if saving() {
            return;
        }
        let value = key_input.read().trim().to_string();
        if value.is_empty() {
            error_msg.set(Some("Paste a key first.".into()));
            return;
        }
        // Snapshot old state first — server UPSERTs return 204 either way,
        // so this is the only way to tell updated vs saved.
        let was_set = provider_keys.read().summary.get(provider_id);
        saving.set(true);
        error_msg.set(None);
        // Local signals die if the modal unmounts mid-save; use try_write(),
        // not .set(), to avoid a panic. `toasts` is context, .write() is safe.
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_provider_key(provider_id, &value).await {
                Ok(()) => {
                    if let Ok(mut k) = key_input.try_write() {
                        *k = String::new();
                    }
                    let verb = if was_set { "updated" } else { "saved" };
                    toasts.write().push(
                        ToastKind::Success,
                        format!("{} key {verb}", label_for(provider_id)),
                    );
                    // Context signals: flip the row to keyed and prune the stale
                    // pending entry even if this input is already gone. Skip when
                    // already keyed (rotation) — a write dirties the whole app.
                    if !was_set {
                        provider_keys.write().summary.set(provider_id, true);
                        pending_builtins.write().remove(provider_id);
                    }
                    if let Some(cb) = on_saved {
                        call_if_mounted(&mounted, cb, ());
                    }
                }
                Err(e) => {
                    // error_msg is user-facing; log the raw wire error to console.
                    web_sys::console::warn_1(&format!("set_provider_key failed: {e}").into());
                    let friendly = friendly_byok_error(&e);
                    match error_msg.try_write() {
                        Ok(mut em) => *em = Some(friendly),
                        // Form is gone — a failed save must not be silent.
                        Err(_) => toasts.write().push(
                            ToastKind::Error,
                            format!("{} key: {friendly}", label_for(provider_id)),
                        ),
                    }
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };
    let mut do_save_click = do_save.clone();

    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            div {
                class: "flex gap-2",
                input {
                    r#type: "password",
                    autocomplete: "off",
                    spellcheck: "false",
                    placeholder: "Paste {provider_label} API key…",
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
                    onclick: move |_| do_save_click(),
                    if saving() { "Saving…" } else { "Save" }
                }
            }
            if let Some(ref err) = *error_msg.read() {
                p { class: "text-xs text-red-400", "{err}" }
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

#[cfg(test)]
mod tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::RefCell;

    thread_local! {
        static STASH: RefCell<Option<Signal<u32>>> = const { RefCell::new(None) };
    }

    static SHOW_ROW: GlobalSignal<bool> = Signal::global(|| true);

    #[component]
    fn Row(reload: Signal<u32>) -> Element {
        STASH.with(|s| *s.borrow_mut() = Some(reload));
        rsx! { div {} }
    }

    #[component]
    fn Section() -> Element {
        let reload = use_signal(|| 0u32);
        rsx! {
            if SHOW_ROW() {
                Row { reload }
            }
        }
    }

    thread_local! {
        static CODEX_STATUS_STASH: RefCell<Option<Signal<Option<crate::models::CodexStatus>>>> = const { RefCell::new(None) };
        static CODEX_RUNNING_STASH: RefCell<Option<Signal<bool>>> = const { RefCell::new(None) };
    }

    #[component]
    fn CodexProgressGuard() -> Element {
        let status = use_signal(|| {
            Some(crate::models::CodexStatus {
                connected: true,
                ..Default::default()
            })
        });
        let running = use_signal(|| true);
        CODEX_STATUS_STASH.with(|s| *s.borrow_mut() = Some(status));
        CODEX_RUNNING_STASH.with(|s| *s.borrow_mut() = Some(running));
        use_refresh_progress_guard(status, running, true);
        rsx! { div { "guard" } }
    }

    #[test]
    fn mounted_codex_invalidation_retires_refresh_progress() {
        let mut dom = VirtualDom::new(CodexProgressGuard);
        dom.rebuild_in_place();
        let mut status = CODEX_STATUS_STASH.with(|s| s.borrow().expect("status rendered"));
        let running = CODEX_RUNNING_STASH.with(|s| s.borrow().expect("progress rendered"));
        assert!(dom.in_runtime(|| *running.peek()));

        dom.in_runtime(|| {
            status.set(Some(crate::models::CodexStatus {
                connected: true,
                needs_relogin: true,
                ..Default::default()
            }));
        });
        dom.render_immediate(&mut NoOpMutations);

        assert!(
            !dom.in_runtime(|| *running.peek()),
            "the mounted reactive effect must clear stale Refreshing progress"
        );
    }

    #[test]
    fn codex_catalog_reopens_sign_in_only_when_relogin_is_needed() {
        let healthy = crate::models::CodexStatus {
            connected: true,
            ..Default::default()
        };
        let expired = crate::models::CodexStatus {
            connected: true,
            needs_relogin: true,
            ..Default::default()
        };
        assert!(codex_catalog_configured(&healthy));
        assert!(!codex_catalog_configured(&expired));
        assert!(!codex_catalog_configured(
            &crate::models::CodexStatus::default()
        ));
    }

    #[test]
    fn inspector_follows_the_pick_and_falls_back_when_it_is_filtered_out() {
        let keys = vec![builtin_key("anthropic"), custom_key("anthropic")];
        assert_eq!(effective_selection(&keys, None), Some("builtin:anthropic"));
        assert_eq!(
            effective_selection(&keys, Some("custom:anthropic")),
            Some("custom:anthropic"),
            "a custom provider sharing a built-in id stays separately selectable"
        );
        assert_eq!(
            effective_selection(&keys[..1], Some("custom:anthropic")),
            Some("builtin:anthropic"),
            "a pick hidden by search or removal falls back to the first row"
        );
        assert_eq!(effective_selection(&[], Some("builtin:anthropic")), None);
    }

    fn context_row(key: &str) -> ModelContextRow {
        ModelContextRow {
            key: key.to_string(),
            concrete_id: key.to_string(),
            label: key.to_string(),
        }
    }

    #[test]
    fn models_dropdown_shows_one_editor_and_none_until_picked() {
        let rows = vec![context_row("openai/a"), context_row("openai/b")];
        assert_eq!(
            effective_model_selection(&rows, None),
            None,
            "the empty option shows no editor"
        );
        assert_eq!(
            effective_model_selection(&rows, Some("openai/b")),
            Some("openai/b"),
            "a pick opens that model's editor directly"
        );
        assert_eq!(
            effective_model_selection(&rows[..1], Some("openai/b")),
            None,
            "a pick removed or filtered out by search closes the editor"
        );
        assert_eq!(
            effective_model_selection(&rows, Some("openai/b")),
            Some("openai/b"),
            "the pick is restored once its row is eligible again"
        );
    }

    // A row that unmounts mid-request must still refresh the list behind it.
    #[test]
    fn bump_reaches_the_section_after_the_row_unmounts() {
        let mut dom = VirtualDom::new(Section);
        dom.rebuild_in_place();
        let mut reload = STASH.with(|s| s.borrow().expect("row rendered"));

        dom.in_runtime(|| *SHOW_ROW.write() = false);
        dom.render_immediate(&mut NoOpMutations);
        dom.in_runtime(|| bump(&mut reload));
        assert_eq!(dom.in_runtime(|| *reload.peek()), 1);
    }
}
