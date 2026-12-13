//! MCP integration detail modal — read-only apart from Authorize.
//!
//! PUT config_patch only supports `kind=http`; MCP create/edit/credential
//! rotation goes through the agent tools — users ask the agent to set it up.
//! Removal works via DELETE; a remote OAuth server is authorized here.

mod desktop;
mod setup;
pub use desktop::DesktopHandoff;

use crate::net::api::{McpAuthorization, McpSetup};
use dioxus::prelude::*;
use setup::SetupForm;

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
    Setup(Box<McpSetup>),
    Ready {
        url: String,
        authorization_server: String,
        server: String,
    },
    Failed(String),
}

/// The OAuth link names both hosts before the user leaves Saturn.
#[component]
pub fn McpAuthorizePanel(
    status: McpStatus,
    name: String,
    stage: AuthorizeStage,
    on_prepare: EventHandler<Option<serde_json::Value>>,
    #[props(default)] desktop: bool,
    #[props(default)] compact: bool,
) -> Element {
    if status != McpStatus::NeedsAuthorization {
        return rsx! {};
    }
    if desktop {
        return rsx! {
            div { class: "text-xs",
                a { class: "text-amber-300 underline", href: "/mcp-setup", target: "_blank", rel: "noopener noreferrer",
                    "Authorize {name} in your browser"
                }
                p { "If prompted, run saturn --browser. Select this canvas and open the integration." }
            }
        };
    }
    let authorizing = stage == AuthorizeStage::Preparing;
    let cta = if compact {
        "self-start text-amber-300 text-xs font-medium hover:text-gray-200 disabled:opacity-60"
    } else {
        "self-start px-2.5 py-1 rounded bg-amber-500 text-gray-950 text-[11px] font-medium hover:bg-amber-400 disabled:opacity-60"
    };
    let button_label = if authorizing {
        "Preparing…".into()
    } else if compact {
        "Authorize".into()
    } else {
        format!("Authorize {name}…")
    };
    rsx! {
        div {
            class: if compact { "flex flex-col gap-1 min-w-0" } else { "flex flex-col gap-2 px-2 py-2 bg-amber-900/20 border border-amber-700/40 rounded" },
            if let AuthorizeStage::Setup(setup) = stage {
                SetupForm { setup, on_prepare }
            } else if let AuthorizeStage::Ready { url, authorization_server, server } = stage {
                span { class: "text-[11px] text-amber-200 break-all",
                    "Sign in at {authorization_server} to connect {server}."
                }
                div { class: "flex flex-wrap items-baseline gap-2",
                    a {
                        class: cta,
                        href: "{url}",
                        target: "_blank",
                        rel: "noopener noreferrer",
                        "Continue to {authorization_server}"
                    }
                    button {
                        r#type: "button",
                        class: "text-xs text-gray-400 hover:text-gray-200",
                        aria_label: "Retry authorization for {name}",
                        onclick: move |_| on_prepare.call(None),
                        "Retry"
                    }
                }
            } else {
                if !compact {
                    span { class: "text-[11px] text-amber-200",
                        "{name} needs you to sign in before agents can use it."
                    }
                }
                if let AuthorizeStage::Failed(error) = stage {
                    span { class: "text-[11px] text-red-300", role: "alert",
                        "Authorize failed: {error}"
                    }
                }
                button {
                    r#type: "button",
                    class: cta,
                    aria_label: if compact && !authorizing { Some(format!("Authorize {name}")) } else { None },
                    disabled: authorizing,
                    onclick: move |_| on_prepare.call(None),
                    "{button_label}"
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct AuthorizeTarget {
    integration_id: String,
    agent_id: Option<String>,
}

/// Fetches the consent link on demand and keeps it only in the mounted CTA.
#[component]
pub fn McpAuthorize(
    integration_id: String,
    name: String,
    status: McpStatus,
    #[props(default)] agent_id: Option<String>,
) -> Element {
    let target = AuthorizeTarget {
        integration_id,
        agent_id,
    };
    let compact = target.agent_id.is_some();
    let mut tagged = use_signal(|| (AuthorizeTarget::default(), AuthorizeStage::Idle));
    let stage = shown_stage(&tagged.read(), &target);
    let on_prepare = move |submission| {
        let target = target.clone();
        if matches!(&*tagged.peek(), (active, AuthorizeStage::Preparing) if active == &target) {
            return;
        }
        tagged.set((target.clone(), AuthorizeStage::Preparing));
        spawn(async move {
            let next = match crate::net::api::authorize_mcp_integration(
                &target.integration_id,
                target.agent_id.as_deref(),
                submission,
            )
            .await
            {
                Ok(McpAuthorization::Setup { setup }) => AuthorizeStage::Setup(setup),
                Ok(McpAuthorization::Ready {
                    authorization_url,
                    authorization_server,
                    server,
                }) => AuthorizeStage::Ready {
                    url: authorization_url,
                    authorization_server,
                    server,
                },
                Err(e) => AuthorizeStage::Failed(e),
            };
            if let Ok(mut current) = tagged.try_write() {
                if current.0 == target {
                    current.1 = next;
                }
            }
        });
    };
    #[cfg(target_arch = "wasm32")]
    let desktop = web_sys::window()
        .and_then(|w| w.navigator().user_agent().ok())
        .is_some_and(|ua| {
            ua.split_ascii_whitespace()
                .any(|part| part == "SaturnDesktop/1")
        });
    #[cfg(not(target_arch = "wasm32"))]
    let desktop = false;
    rsx! {
        McpAuthorizePanel { status, name, stage, on_prepare, compact, desktop }
    }
}

fn shown_stage(
    tagged: &(AuthorizeTarget, AuthorizeStage),
    target: &AuthorizeTarget,
) -> AuthorizeStage {
    if &tagged.0 == target {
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
        assert!(
            ready.contains("aria-label=\"Retry authorization for linear\""),
            "{ready}"
        );
        let preparing = render(McpStatus::NeedsAuthorization, AuthorizeStage::Preparing);
        assert!(!preparing.contains("<a "), "{preparing}");
        assert!(preparing.contains("disabled"), "{preparing}");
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
        let target = AuthorizeTarget {
            integration_id: "int-a".into(),
            agent_id: Some("agent-a".into()),
        };
        let tagged = (target.clone(), ready.clone());
        assert_eq!(shown_stage(&tagged, &target), ready);
        assert_eq!(
            shown_stage(
                &tagged,
                &AuthorizeTarget {
                    integration_id: "int-b".into(),
                    ..target.clone()
                }
            ),
            AuthorizeStage::Idle
        );
        assert_eq!(
            shown_stage(
                &tagged,
                &AuthorizeTarget {
                    agent_id: Some("agent-b".into()),
                    ..target
                }
            ),
            AuthorizeStage::Idle
        );
    }
    #[test]
    fn setup_separates_provider_metadata_from_agent_suggestions() {
        let mut response = serde_json::json!({"setup":{
            "server":"mcp.example", "issuer":"https://issuer.example/",
            "authorization_endpoint":"https://auth.example/start", "token_endpoint":"https://token.example/token",
            "redirect_uri":"https://saturn.example/callback", "client_saved":false,
            "scopes":["read", "write"], "secret_required":true,"secret_supported":true,
            "guide":{"steps":["<input>"], "recommended_scopes":["write"], "client_url":"https://provider.example/register"}
        }});
        let panel = |response| {
            let McpAuthorization::Setup { setup } = serde_json::from_value(response).unwrap()
            else {
                panic!()
            };
            render(McpStatus::NeedsAuthorization, AuthorizeStage::Setup(setup))
        };
        let html = panel(response.clone());
        assert!(html.contains("&#60;input&#62;"), "{html}");
        assert!(html.contains("https://token.example/token"));
        assert!(html.contains("https://saturn.example/callback"));
        assert!(html.contains("href=\"https://provider.example/register\""));
        assert!(html.contains("rel=\"noopener noreferrer\""));
        assert_eq!(html.matches("type=\"password\"").count(), 2);
        assert_eq!(html.matches("type=\"checkbox\"").count(), 2);
        assert!(!html.contains("checked"));
        response["setup"]["guide"]["client_url"] = "javascript:alert(1)".into();
        assert!(!panel(response.clone()).contains("href="));
        response["setup"]["guide"] = serde_json::Value::Null;
        response["setup"]["client_saved"] = true.into();
        let saved = panel(response);
        assert!(saved.contains("Use saved client"));
        assert!(!saved.contains("password"));
    }
}
