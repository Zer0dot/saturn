//! MCP integration detail modal — read-only.
//!
//! Saturn REST `PUT /agents/{id}/integrations/{int_id}` accepts `config_patch`
//! only for `kind=http`. MCP creation/edit/credential rotation flows
//! through the agent tool (`create_mcp_integration`) — the UX path is
//! "ask the agent to set this up." Removal still works (DELETE handles
//! both detach and hard-delete).

use dioxus::prelude::*;

use crate::components::integrations::{DetailField, DetailModal};
use crate::models::{
    CredentialStatus, Integration, IntegrationConfig, IntegrationsState, McpIntegrationConfig,
    McpServerKind, McpStatus, ToastKind, ToastState,
};
use crate::net::api;

#[component]
pub fn McpDetailModal(integration: Integration, on_close: EventHandler<()>) -> Element {
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let cfg: McpIntegrationConfig = match &integration.config {
        IntegrationConfig::Mcp(c) => c.clone(),
        _ => {
            on_close.call(());
            return rsx! {};
        }
    };

    let aid_remove = integration.agent_id.clone();
    let id_remove = integration.id.clone();
    let name_remove = integration.name.clone();
    let on_remove = move |_| {
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(&format!(
                    "Remove MCP integration \u{201C}{name_remove}\u{201D}? This cannot be undone."
                ))
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        let aid = aid_remove.clone();
        let id = id_remove.clone();
        let close = on_close;
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_integration(&aid, &id).await {
                Ok(()) => {
                    let mut s = integrations.write();
                    s.forget(&id);
                    s.invalidate_agent(&aid);
                    drop(s);
                    toasts
                        .write()
                        .push(ToastKind::Success, "MCP integration removed");
                    close.call(());
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Remove failed: {e}"));
                }
            }
        });
    };

    let kind_label = match cfg.server_kind {
        McpServerKind::Stdio => "stdio",
        McpServerKind::Http => "http",
        McpServerKind::Sse => "sse",
    };

    let (status_label, status_class) = match cfg.status {
        McpStatus::Connecting => ("connecting", "text-blue-400 animate-pulse"),
        McpStatus::Connected => ("connected", "text-emerald-400"),
        McpStatus::Disconnected => ("disconnected", "text-gray-500"),
        McpStatus::Error => ("error", "text-red-400"),
    };

    let (cred_label, cred_class) = match cfg.credential_status {
        CredentialStatus::Set => Some(("set", "text-emerald-400")),
        CredentialStatus::Missing => Some(("missing", "text-amber-300")),
        CredentialStatus::NotApplicable => None,
    }
    .unzip();

    let tool_namespace = format!("mcp_{}_*", integration.name);
    let tools = cfg.available_tools.clone();
    let tools_empty = tools.is_empty();

    rsx! {
        DetailModal {
            title: integration.name.clone(),
            badge_text: kind_label.to_string(),
            badge_class: "bg-gray-800 text-gray-300".to_string(),
            header_truncate: true,
            on_close: move |_| on_close.call(()),
            on_remove: on_remove,

            div {
                class: "px-4 py-3 space-y-3 text-xs text-gray-300",

                DetailField { label: "Status".to_string(),
                    span { class: "{status_class}", "{status_label}" }
                }

                DetailField { label: "Server target".to_string(),
                    div {
                        class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded font-mono text-[11px] text-gray-200 break-all",
                        "{cfg.server_target}"
                    }
                }

                if let (Some(label), Some(class)) = (cred_label, cred_class) {
                    DetailField { label: "Credentials".to_string(),
                        span { class: "{class}", "{label}" }
                    }
                }

                if let Some(err) = cfg.last_error.as_ref() {
                    DetailField { label: "Last error".to_string(),
                        div {
                            class: "px-2 py-1.5 bg-red-900/20 border border-red-900/40 rounded text-[11px] text-red-300 whitespace-pre-wrap break-words",
                            "{err}"
                        }
                    }
                }

                DetailField { label: format!("Tools ({})", tools.len()),
                    if tools_empty {
                        div {
                            class: "text-[11px] text-gray-500 italic",
                            if cfg.status == McpStatus::Connecting {
                                "Handshake in progress\u{2026}"
                            } else {
                                "No tools advertised."
                            }
                        }
                    } else {
                        div {
                            class: "text-[10px] text-gray-500 mb-1",
                            "Exposed to the agent as "
                            span { class: "font-mono text-gray-400", "{tool_namespace}" }
                        }
                        div {
                            class: "flex flex-wrap gap-1",
                            for tool in tools.iter() {
                                span {
                                    key: "{tool}",
                                    class: "px-1.5 py-0.5 bg-gray-800 border border-gray-700 rounded font-mono text-[10px] text-gray-300",
                                    "{tool}"
                                }
                            }
                        }
                    }
                }
            }

            div {
                class: "px-4 py-2 border-t border-gray-800 bg-gray-950/50",
                div {
                    class: "text-[10px] text-gray-500 leading-relaxed",
                    "To change the server, rotate credentials, or reconnect, ask the agent — for example: \u{201C}Recreate this MCP integration with a new token.\u{201D} Direct edit isn't wired yet."
                }
            }
        }
    }
}
