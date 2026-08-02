//! MCP integration detail modal — read-only.
//!
//! PUT config_patch only supports `kind=http`; MCP create/edit/credential
//! rotation goes through the agent tool (`create_mcp_integration`) — users
//! ask the agent to set it up. Removal still works via DELETE.

use dioxus::prelude::*;

use crate::components::integrations::{DetailField, DetailModal};
use crate::models::{
    CredentialStatus, Integration, IntegrationConfig, McpIntegrationConfig, McpServerKind,
    McpStatus,
};

#[component]
pub fn McpDetailModal(integration: Integration, on_close: EventHandler<()>) -> Element {
    let cfg: McpIntegrationConfig = match &integration.config {
        IntegrationConfig::Mcp(c) => c.clone(),
        _ => {
            on_close.call(());
            return rsx! {};
        }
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
            agent_id: integration.agent_id.clone(),
            integration_id: integration.id.clone(),
            remove_noun: "MCP integration".to_string(),
            removed_toast: "MCP integration removed".to_string(),
            on_close: move |_| on_close.call(()),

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
