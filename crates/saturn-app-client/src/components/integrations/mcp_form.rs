//! MCP integration detail modal — read-only apart from Authorize.
//!
//! PUT config_patch only supports `kind=http`; MCP create/edit/credential
//! rotation goes through the agent tools — users ask the agent to set it up.
//! Removal works via DELETE; a remote OAuth server is authorized here.

use dioxus::prelude::*;

use crate::components::integrations::{DetailField, DetailModal};
use crate::models::{
    CredentialStatus, Integration, IntegrationConfig, McpIntegrationConfig, McpServerKind,
    McpStatus,
};

/// Where the user's Authorize click stands.
#[derive(Clone, Debug, PartialEq)]
pub enum AuthorizeStage {
    Idle,
    Preparing,
    Ready {
        url: String,
        authorization_server: String,
        server: String,
    },
    Failed(String),
}

/// The Authorize call to action for a remote server awaiting the user's
/// OAuth grant. Names both hosts before the user leaves Saturn.
#[component]
pub fn McpAuthorizePanel(
    status: McpStatus,
    name: String,
    stage: AuthorizeStage,
    on_prepare: EventHandler<()>,
) -> Element {
    if status != McpStatus::NeedsAuthorization {
        return rsx! {};
    }
    let ready = match &stage {
        AuthorizeStage::Ready {
            url,
            authorization_server,
            server,
        } => Some((url.clone(), authorization_server.clone(), server.clone())),
        _ => None,
    };
    let failed = match &stage {
        AuthorizeStage::Failed(e) => Some(e.clone()),
        _ => None,
    };
    let preparing = stage == AuthorizeStage::Preparing;
    rsx! {
        div {
            class: "flex flex-col gap-2 px-2 py-2 bg-amber-900/20 border border-amber-700/40 rounded",
            if let Some((url, authorization_server, server)) = ready {
                span { class: "text-[11px] text-amber-200",
                    "Sign in at {authorization_server} to connect {server}."
                }
                a {
                    class: "self-start px-2.5 py-1 rounded bg-amber-500 text-gray-950 text-[11px] font-medium hover:bg-amber-400",
                    href: "{url}",
                    target: "_blank",
                    rel: "noopener noreferrer",
                    "Continue to {authorization_server}"
                }
            } else {
                span { class: "text-[11px] text-amber-200",
                    "{name} needs you to sign in before agents can use it."
                }
                if let Some(error) = failed {
                    span { class: "text-[11px] text-red-300", "Authorize failed: {error}" }
                }
                button {
                    r#type: "button",
                    class: "self-start px-2.5 py-1 rounded bg-amber-500 text-gray-950 text-[11px] font-medium hover:bg-amber-400 disabled:opacity-60",
                    disabled: preparing,
                    onclick: move |_| on_prepare.call(()),
                    if preparing { "Preparing…" } else { "Authorize {name}…" }
                }
            }
        }
    }
}

/// Fetches the consent link on demand and renders [`McpAuthorizePanel`].
#[component]
pub fn McpAuthorize(integration_id: String, name: String, status: McpStatus) -> Element {
    // Tagged with its integration so a reused component never shows another's link.
    let mut tagged = use_signal(|| (String::new(), AuthorizeStage::Idle));
    let stage = shown_stage(&tagged.read(), &integration_id);
    let on_prepare = move |_| {
        let id = integration_id.clone();
        tagged.set((id.clone(), AuthorizeStage::Preparing));
        spawn(async move {
            let next = match crate::net::api::authorize_mcp_integration(&id).await {
                Ok(started) => AuthorizeStage::Ready {
                    url: started.authorization_url,
                    authorization_server: started.authorization_server,
                    server: started.server,
                },
                Err(e) => AuthorizeStage::Failed(e),
            };
            if let Ok(mut current) = tagged.try_write() {
                if current.0 == id {
                    current.1 = next;
                }
            }
        });
    };
    rsx! {
        McpAuthorizePanel { status, name, stage, on_prepare }
    }
}

fn shown_stage(tagged: &(String, AuthorizeStage), integration_id: &str) -> AuthorizeStage {
    if tagged.0 == integration_id {
        tagged.1.clone()
    } else {
        AuthorizeStage::Idle
    }
}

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
        McpStatus::PendingCredentials => ("waiting for credentials", "text-amber-300"),
        McpStatus::NeedsAuthorization => ("needs authorization", "text-amber-300"),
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

                McpAuthorize { integration_id: integration.id.clone(), name: integration.name.clone(), status: cfg.status }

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

#[cfg(test)]
mod tests {
    use super::*;

    fn render(status: McpStatus, stage: AuthorizeStage) -> String {
        let mut dom = VirtualDom::new_with_props(
            |(status, stage): (McpStatus, AuthorizeStage)| {
                rsx! {
                    McpAuthorizePanel { status, name: "linear".to_string(), stage, on_prepare: move |_| {} }
                }
            },
            (status, stage),
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn authorize_appears_only_while_a_grant_is_needed() {
        let waiting = render(McpStatus::NeedsAuthorization, AuthorizeStage::Idle);
        assert!(waiting.contains("Authorize linear"), "{waiting}");
        assert!(waiting.contains("<button"), "{waiting}");
        for status in [
            McpStatus::Connected,
            McpStatus::Connecting,
            McpStatus::Error,
            McpStatus::PendingCredentials,
        ] {
            assert!(
                !render(status, AuthorizeStage::Idle).contains("Authorize"),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_prepared_link_names_both_hosts_and_opens_without_an_opener() {
        let ready = render(
            McpStatus::NeedsAuthorization,
            AuthorizeStage::Ready {
                url: "https://auth.example/authorize?x=1".into(),
                authorization_server: "auth.example".into(),
                server: "mcp.example".into(),
            },
        );
        assert!(
            ready.contains("Sign in at auth.example to connect mcp.example"),
            "{ready}"
        );
        assert!(ready.contains("rel=\"noopener noreferrer\""), "{ready}");
        assert!(ready.contains("target=\"_blank\""), "{ready}");
        assert!(ready.contains("https://auth.example/authorize"), "{ready}");
        let failed = render(
            McpStatus::NeedsAuthorization,
            AuthorizeStage::Failed("boom".into()),
        );
        assert!(failed.contains("Authorize failed: boom"), "{failed}");
    }

    #[test]
    fn statuses_parse_the_runtime_wire_form() {
        let status: McpStatus = serde_json::from_str("\"needs_authorization\"").unwrap();
        assert_eq!(status, McpStatus::NeedsAuthorization);
        let pending: McpStatus = serde_json::from_str("\"pending_credentials\"").unwrap();
        assert_eq!(pending, McpStatus::PendingCredentials);
    }

    #[test]
    fn a_prepared_link_belongs_only_to_its_integration() {
        let ready = AuthorizeStage::Ready {
            url: "https://auth.example/a".into(),
            authorization_server: "auth.example".into(),
            server: "mcp.example".into(),
        };
        let tagged = ("int-a".to_string(), ready.clone());
        assert_eq!(shown_stage(&tagged, "int-a"), ready);
        assert_eq!(shown_stage(&tagged, "int-b"), AuthorizeStage::Idle);
    }
}
