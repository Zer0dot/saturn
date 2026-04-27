//! HTTP integration Add/Edit modal. Phase 2/3 unified.
//!
//! AMS contract:
//! - POST `/agents/{id}/integrations` (kind=http) accepts `credential_token`
//!   only on create. Add mode shows the masked input.
//! - PUT `/agents/{id}/integrations/{id}` accepts `{ name?, config_patch? }`.
//!   No credential update path until Stream 4a's agent flow lands. Edit mode
//!   hides the credential input entirely.
//! - `auth_kind` ∈ none | bearer | api_key | basic. OAuth excluded.
//!
//! Body schema is edited as raw JSON in a textarea — dev-tool aesthetic and
//! AMS accepts any `serde_json::Value`. We parse-validate before submit.

use std::collections::HashMap;

use dioxus::prelude::*;

use crate::models::{
    HttpAuthKind, HttpIntegrationConfig, Integration, IntegrationConfig, IntegrationsState,
    ToastKind, ToastState,
};
use crate::net::api;

/// `Some(integration)` → Edit mode (prefilled, hides credential input).
/// `None` → Add mode.
#[component]
pub fn HttpFormModal(
    agent_id: String,
    existing: Option<Integration>,
    on_close: EventHandler<()>,
) -> Element {
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let is_edit = existing.is_some();
    let existing_id = existing.as_ref().map(|i| i.id.clone());

    // Seed form fields. In Edit mode, prefer the full detail (which we passed
    // in via `existing`); in Add mode, sane defaults.
    let initial = existing.as_ref().and_then(|i| match &i.config {
        IntegrationConfig::Http(cfg) => Some((i.name.clone(), cfg.clone())),
        _ => None,
    });
    let (init_name, init_cfg) = initial.unwrap_or_else(|| {
        (
            String::new(),
            HttpIntegrationConfig {
                url: String::new(),
                method: "POST".to_string(),
                headers: HashMap::new(),
                body_schema: serde_json::json!({}),
                auth_kind: HttpAuthKind::None,
                credential_status: crate::models::CredentialStatus::NotApplicable,
                tool_name: String::new(),
                tool_description: String::new(),
            },
        )
    });

    let mut name = use_signal(|| init_name.clone());
    let mut url_field = use_signal(|| init_cfg.url.clone());
    let mut method = use_signal(|| init_cfg.method.clone());
    // Headers as a Vec<(k, v)> so the +/- buttons can manipulate it
    // positionally without HashMap key collisions.
    let headers = use_signal(|| {
        init_cfg
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
    });
    let mut body_schema_text = use_signal(|| {
        serde_json::to_string_pretty(&init_cfg.body_schema)
            .unwrap_or_else(|_| "{}".to_string())
    });
    let mut body_schema_err = use_signal(|| Option::<String>::None);
    let mut auth_kind = use_signal(|| init_cfg.auth_kind);
    let mut credential = use_signal(String::new);
    let mut tool_description = use_signal(|| init_cfg.tool_description.clone());

    let mut saving = use_signal(|| false);
    let mut form_err = use_signal(|| Option::<String>::None);

    let aid_save = agent_id.clone();
    let save = move |_| {
        if saving() {
            return;
        }
        // Parse body_schema
        let body_text = body_schema_text.read().clone();
        let parsed_body: serde_json::Value = match serde_json::from_str(&body_text) {
            Ok(v) => v,
            Err(e) => {
                body_schema_err.set(Some(format!("Invalid JSON: {e}")));
                return;
            }
        };
        body_schema_err.set(None);

        // Validation
        let n = name.read().trim().to_string();
        if n.is_empty() {
            form_err.set(Some("Name is required.".to_string()));
            return;
        }
        let u = url_field.read().trim().to_string();
        if u.is_empty() {
            form_err.set(Some("URL is required.".to_string()));
            return;
        }
        // Tool name shown to the agent matches the integration name. Keeps
        // the form simple; AMS still requires a tool_name field on the wire.
        let tn = n.clone();
        form_err.set(None);

        let m = method.read().clone();
        let h_map: HashMap<String, String> = headers
            .read()
            .iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| (k.trim().to_string(), v.clone()))
            .collect();
        let ak = *auth_kind.read();
        let td = tool_description.read().clone();
        let cred = credential.read().clone();
        let aid = aid_save.clone();
        let existing_id = existing_id.clone();

        saving.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            let result = if let Some(int_id) = existing_id.as_deref() {
                // Edit: PUT with name + config_patch (no credential update).
                let patch = serde_json::json!({
                    "url": u,
                    "method": m,
                    "headers": h_map,
                    "body_schema": parsed_body,
                    "auth_kind": auth_kind_str(ak),
                    "tool_name": tn,
                    "tool_description": td,
                });
                api::update_integration(&aid, int_id, Some(&n), Some(&patch)).await
            } else {
                // Add: POST with full body + optional credential.
                let cred_opt = if cred.is_empty() { None } else { Some(cred.as_str()) };
                api::create_http_integration(
                    &aid, &n, &u, &m, &h_map, &parsed_body, ak, cred_opt, &tn, &td,
                )
                .await
            };

            match result {
                Ok(integration) => {
                    let id_for_invalidate = integration.agent_id.clone();
                    let mut s = integrations.write();
                    s.put_detail(integration);
                    s.invalidate_agent(&id_for_invalidate);
                    drop(s);
                    toasts.write().push(
                        ToastKind::Success,
                        if is_edit { "Integration updated" } else { "Integration created" },
                    );
                    on_close.call(());
                }
                Err(e) => {
                    form_err.set(Some(e));
                }
            }
            saving.set(false);
        });
    };

    let modal_title = if is_edit {
        "Edit HTTP integration"
    } else {
        "Add HTTP integration"
    };

    rsx! {
        div {
            class: "fixed inset-0 bg-black/50 z-[10001] flex items-center justify-center",
            onclick: move |_| on_close.call(()),
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg shadow-2xl w-[520px] max-h-[88vh] flex flex-col",
                onclick: move |evt| evt.stop_propagation(),

                // Header
                div {
                    class: "flex items-center justify-between p-3 border-b border-gray-700",
                    h3 {
                        class: "text-sm font-bold text-white",
                        "{modal_title}"
                    }
                    button {
                        class: "text-gray-400 hover:text-white text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }

                // Body
                div {
                    class: "flex-1 overflow-y-auto p-4 flex flex-col gap-3 text-xs",

                    LabeledInput {
                        label: "Name".to_string(),
                        placeholder: "post_thing".to_string(),
                        value: name.read().clone(),
                        on_input: move |v| name.set(v),
                    }

                    div {
                        class: "flex gap-2",
                        div {
                            class: "w-24 shrink-0",
                            label {
                                class: "block text-[10px] uppercase tracking-wide text-gray-400 mb-1",
                                "Method"
                            }
                            select {
                                class: "w-full bg-gray-800 border border-gray-700 rounded px-2 py-1 text-xs text-gray-200",
                                value: "{method}",
                                onchange: move |evt| method.set(evt.value()),
                                option { value: "GET", "GET" }
                                option { value: "POST", "POST" }
                                option { value: "PUT", "PUT" }
                                option { value: "PATCH", "PATCH" }
                                option { value: "DELETE", "DELETE" }
                            }
                        }
                        div {
                            class: "flex-1 min-w-0",
                            LabeledInput {
                                label: "URL".to_string(),
                                placeholder: "https://example.com/api".to_string(),
                                value: url_field.read().clone(),
                                on_input: move |v| url_field.set(v),
                            }
                        }
                    }

                    HeadersEditor { rows: headers }

                    div {
                        label {
                            class: "block text-[10px] uppercase tracking-wide text-gray-400 mb-1",
                            "Body schema (JSON)"
                        }
                        textarea {
                            class: "w-full h-24 bg-gray-800 border border-gray-700 rounded p-2 font-mono text-[11px] text-gray-200 resize-y focus:outline-none focus:border-blue-500",
                            placeholder: "{{}}",
                            value: "{body_schema_text}",
                            oninput: move |evt| body_schema_text.set(evt.value()),
                        }
                        if let Some(err) = body_schema_err.read().as_ref() {
                            p { class: "text-[10px] text-red-400 mt-1", "{err}" }
                        }
                    }

                    div {
                        class: "flex gap-2",
                        div {
                            class: "w-32 shrink-0",
                            label {
                                class: "block text-[10px] uppercase tracking-wide text-gray-400 mb-1",
                                "Auth"
                            }
                            select {
                                class: "w-full bg-gray-800 border border-gray-700 rounded px-2 py-1 text-xs text-gray-200",
                                value: "{auth_kind_str(*auth_kind.read())}",
                                onchange: move |evt| {
                                    auth_kind.set(parse_auth_kind(&evt.value()));
                                },
                                option { value: "none", "none" }
                                option { value: "bearer", "bearer" }
                                option { value: "api_key", "api_key" }
                                option { value: "basic", "basic" }
                            }
                        }
                        if !is_edit && *auth_kind.read() != HttpAuthKind::None {
                            div {
                                class: "flex-1 min-w-0",
                                label {
                                    class: "block text-[10px] uppercase tracking-wide text-gray-400 mb-1",
                                    "Credential"
                                }
                                input {
                                    r#type: "password",
                                    class: "w-full bg-gray-800 border border-gray-700 rounded px-2 py-1 text-xs text-gray-200 focus:outline-none focus:border-blue-500",
                                    placeholder: "Token (optional — agent can be asked later)",
                                    value: "{credential}",
                                    oninput: move |evt| credential.set(evt.value()),
                                }
                            }
                        }
                    }
                    if is_edit {
                        p {
                            class: "text-[10px] text-gray-500 -mt-1",
                            "Credentials can't be updated here yet — delete and recreate to rotate, or wait for the agent to ask."
                        }
                    }

                    div {
                        label {
                            class: "block text-[10px] uppercase tracking-wide text-gray-400 mb-1",
                            "Tool description"
                        }
                        textarea {
                            class: "w-full h-16 bg-gray-800 border border-gray-700 rounded p-2 text-xs text-gray-200 resize-none focus:outline-none focus:border-blue-500",
                            placeholder: "Description shown to the agent in its tool list",
                            value: "{tool_description}",
                            oninput: move |evt| tool_description.set(evt.value()),
                        }
                    }

                    if let Some(err) = form_err.read().as_ref() {
                        p {
                            class: "text-xs text-red-400 px-2 py-1.5 bg-red-900/20 border border-red-900/40 rounded",
                            "{err}"
                        }
                    }
                }

                // Footer
                div {
                    class: "flex items-center justify-end gap-2 p-3 border-t border-gray-700",
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-gray-300 rounded border border-gray-700",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-blue-600 hover:bg-blue-500 text-white rounded disabled:opacity-50",
                        disabled: saving(),
                        onclick: save,
                        if saving() { "Saving…" } else if is_edit { "Save" } else { "Create" }
                    }
                }
            }
        }
    }
}

#[component]
fn LabeledInput(
    label: String,
    placeholder: String,
    value: String,
    on_input: EventHandler<String>,
) -> Element {
    rsx! {
        div {
            label {
                class: "block text-[10px] uppercase tracking-wide text-gray-400 mb-1",
                "{label}"
            }
            input {
                r#type: "text",
                class: "w-full bg-gray-800 border border-gray-700 rounded px-2 py-1 text-xs text-gray-200 focus:outline-none focus:border-blue-500",
                placeholder: "{placeholder}",
                value: "{value}",
                oninput: move |evt| on_input.call(evt.value()),
            }
        }
    }
}

#[component]
fn HeadersEditor(rows: Signal<Vec<(String, String)>>) -> Element {
    let row_list = rows.read().clone();
    rsx! {
        div {
            div {
                class: "flex items-center justify-between mb-1",
                label {
                    class: "block text-[10px] uppercase tracking-wide text-gray-400",
                    "Headers"
                }
                button {
                    class: "text-[10px] px-1.5 py-0.5 bg-gray-800 hover:bg-gray-700 border border-gray-700 rounded text-gray-300",
                    onclick: move |_| {
                        rows.write().push((String::new(), String::new()));
                    },
                    "+ Add"
                }
            }
            for (i, (k, v)) in row_list.iter().enumerate() {
                div {
                    key: "{i}",
                    class: "flex gap-1 mb-1",
                    input {
                        r#type: "text",
                        class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 rounded px-2 py-1 text-[11px] font-mono text-gray-200 focus:outline-none focus:border-blue-500",
                        placeholder: "Header-Name",
                        value: "{k}",
                        oninput: move |evt| {
                            if let Some(row) = rows.write().get_mut(i) {
                                row.0 = evt.value();
                            }
                        },
                    }
                    input {
                        r#type: "text",
                        class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 rounded px-2 py-1 text-[11px] font-mono text-gray-200 focus:outline-none focus:border-blue-500",
                        placeholder: "value",
                        value: "{v}",
                        oninput: move |evt| {
                            if let Some(row) = rows.write().get_mut(i) {
                                row.1 = evt.value();
                            }
                        },
                    }
                    button {
                        class: "text-[10px] px-2 py-1 bg-gray-800 hover:bg-rose-900 border border-gray-700 hover:border-rose-800 rounded text-gray-400 hover:text-rose-200",
                        onclick: move |_| {
                            let mut w = rows.write();
                            if i < w.len() {
                                w.remove(i);
                            }
                        },
                        "\u{00d7}"
                    }
                }
            }
        }
    }
}

fn auth_kind_str(k: HttpAuthKind) -> &'static str {
    match k {
        HttpAuthKind::None => "none",
        HttpAuthKind::Bearer => "bearer",
        HttpAuthKind::ApiKey => "api_key",
        HttpAuthKind::Basic => "basic",
    }
}

fn parse_auth_kind(s: &str) -> HttpAuthKind {
    match s {
        "bearer" => HttpAuthKind::Bearer,
        "api_key" => HttpAuthKind::ApiKey,
        "basic" => HttpAuthKind::Basic,
        _ => HttpAuthKind::None,
    }
}
