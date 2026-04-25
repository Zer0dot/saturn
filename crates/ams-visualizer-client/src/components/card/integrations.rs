//! Integrations tab body. Phase 1: stubbed data only, no real API or SSE.
//!
//! Renders per-agent integrations grouped by kind: HTTP, MCP, Triggers
//! (schedules + webhooks). Each row carries provenance attribution, scope
//! badge, credential status, and kind-specific fields. The stub fetch lives
//! in `net/api::fetch_integrations`; Phase 3 swaps it for real REST + SSE.

use dioxus::prelude::*;

use crate::helpers::color::user_color;
use crate::helpers::format::{relative_future, relative_time, truncate_text};
use crate::helpers::hooks::use_tick;
use crate::models::{
    CredentialStatus, GraphState, HttpAuthKind, HttpIntegrationConfig, Integration,
    IntegrationConfig, IntegrationKind, IntegrationScope, McpIntegrationConfig, McpStatus,
    ScheduleConfig, UsersState, WebhookConfig,
};
use crate::net::api;

#[component]
pub fn IntegrationsView(agent_id: String) -> Element {
    // Re-render every 10s so relative-time strings stay fresh.
    let _tick = use_tick(10_000);

    let mut current_agent = use_signal(String::new);
    let mut entries = use_signal(Vec::<Integration>::new);
    let mut loaded = use_signal(|| false);
    let mut error = use_signal(|| Option::<String>::None);

    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        entries.set(Vec::new());
        loaded.set(false);
        error.set(None);
    }

    let _fetch = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || loaded() {
                return;
            }
            match api::fetch_integrations(&id).await {
                Ok(list) => {
                    entries.set(list);
                    loaded.set(true);
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("fetch_integrations failed: {e}").into());
                    error.set(Some(e));
                    loaded.set(true);
                }
            }
        }
    });

    let list = entries.read().clone();
    let is_loading = !loaded();
    let err = error.read().clone();

    let http: Vec<Integration> = list
        .iter()
        .filter(|i| i.kind() == IntegrationKind::Http)
        .cloned()
        .collect();
    let mcp: Vec<Integration> = list
        .iter()
        .filter(|i| i.kind() == IntegrationKind::Mcp)
        .cloned()
        .collect();
    let triggers: Vec<Integration> = list
        .iter()
        .filter(|i| matches!(i.kind(), IntegrationKind::Schedule | IntegrationKind::Webhook))
        .cloned()
        .collect();

    let all_empty = list.is_empty();

    rsx! {
        div {
            class: "h-full overflow-y-auto px-3 py-2 text-xs text-gray-200",

            // Loading banner — always rendered, hidden when not loading
            div {
                class: if is_loading && err.is_none() {
                    "py-4 text-center text-gray-500"
                } else {
                    "hidden"
                },
                "Loading integrations…"
            }

            // Error banner
            div {
                class: if err.is_some() {
                    "py-2 px-3 mb-2 text-red-400 bg-red-900/20 border border-red-900/40 rounded text-[11px]"
                } else {
                    "hidden"
                },
                if let Some(e) = err.as_ref() {
                    "Failed to load: {e}"
                }
            }

            // Global empty state — when loaded + every section empty
            div {
                class: if !is_loading && err.is_none() && all_empty {
                    "py-8 px-4 text-center"
                } else {
                    "hidden"
                },
                div {
                    class: "text-sm text-gray-300 font-medium mb-2",
                    "No integrations yet"
                }
                div {
                    class: "text-[11px] text-gray-500 leading-relaxed max-w-xs mx-auto",
                    "Try telling this agent: \u{201C}Set up a Slack integration so you can post to #notifications.\u{201D} It'll register the integration itself."
                }
            }

            // Sections
            div {
                class: if !is_loading && err.is_none() && !all_empty { "" } else { "hidden" },

                IntegrationSection {
                    title: "HTTP".to_string(),
                    entries: http,
                    this_agent_id: agent_id.clone(),
                    empty_label: "No HTTP integrations".to_string(),
                }
                IntegrationSection {
                    title: "MCP".to_string(),
                    entries: mcp,
                    this_agent_id: agent_id.clone(),
                    empty_label: "No MCP integrations".to_string(),
                }
                IntegrationSection {
                    title: "Triggers".to_string(),
                    entries: triggers,
                    this_agent_id: agent_id.clone(),
                    empty_label: "No schedules or webhooks".to_string(),
                }
            }
        }
    }
}

#[component]
fn IntegrationSection(
    title: String,
    entries: Vec<Integration>,
    this_agent_id: String,
    empty_label: String,
) -> Element {
    let is_empty = entries.is_empty();
    rsx! {
        div {
            class: "mb-4",
            div {
                class: "text-[10px] uppercase tracking-wider text-gray-500 font-semibold mb-1.5 px-1",
                "{title}"
            }
            div {
                class: if is_empty {
                    "text-[11px] text-gray-600 italic px-2 py-1"
                } else {
                    "hidden"
                },
                "{empty_label}"
            }
            for entry in entries {
                IntegrationRow {
                    key: "{entry.id}",
                    integration: entry,
                    this_agent_id: this_agent_id.clone(),
                }
            }
        }
    }
}

#[component]
fn IntegrationRow(integration: Integration, this_agent_id: String) -> Element {
    let users = use_context::<Signal<UsersState>>();
    let graph = use_context::<Signal<GraphState>>();

    let provenance = resolve_provenance(&integration, &this_agent_id, &users.read(), &graph.read());

    let (scope_label, scope_class) = match integration.scope {
        IntegrationScope::SelfOnly => ("self-only", "text-gray-500 bg-gray-800"),
        IntegrationScope::Shared => ("shared", "text-emerald-400 bg-emerald-900/30"),
        IntegrationScope::PendingReview => ("under review", "text-amber-300 bg-amber-900/30"),
    };

    rsx! {
        div {
            class: "mb-1.5 px-2 py-1.5 bg-gray-850/50 border border-gray-800 rounded hover:border-gray-700",
            style: "background-color: rgba(31,41,55,0.4);",

            // Header line: name + scope badge
            div {
                class: "flex items-center gap-2 mb-1",
                div {
                    class: "text-[12px] font-medium text-gray-100 truncate flex-1",
                    "{integration.name}"
                }
                div {
                    class: "shrink-0 text-[9px] px-1.5 py-0.5 rounded uppercase tracking-wide {scope_class}",
                    "{scope_label}"
                }
            }

            // Kind-specific body
            match &integration.config {
                IntegrationConfig::Http(cfg) => rsx! { HttpRowBody { config: cfg.clone() } },
                IntegrationConfig::Mcp(cfg) => rsx! { McpRowBody { config: cfg.clone() } },
                IntegrationConfig::Schedule(cfg) => rsx! { ScheduleRowBody { config: cfg.clone() } },
                IntegrationConfig::Webhook(cfg) => rsx! { WebhookRowBody { config: cfg.clone() } },
            }

            // Provenance footer
            div {
                class: "mt-1 flex items-center gap-1.5 text-[10px] text-gray-500",
                if let Some(c) = provenance.color.as_ref() {
                    div {
                        class: "w-1.5 h-1.5 rounded-full shrink-0",
                        style: "background-color: {c};",
                    }
                }
                span { "{provenance.label}" }
                span { class: "text-gray-700", "·" }
                span { "{relative_time(integration.created_at as f64)}" }
            }
        }
    }
}

#[component]
fn HttpRowBody(config: HttpIntegrationConfig) -> Element {
    let auth = match config.auth_kind {
        HttpAuthKind::None => "no auth",
        HttpAuthKind::Bearer => "bearer",
        HttpAuthKind::ApiKey => "api key",
        HttpAuthKind::Basic => "basic",
    };
    let cred = cred_status_pill(config.credential_status);
    let url_short = truncate_text(&config.url, 56);
    rsx! {
        div {
            class: "flex flex-col gap-0.5 text-[10px] text-gray-400 font-mono",
            div {
                class: "flex items-center gap-1.5",
                span {
                    class: "px-1 py-0.5 bg-gray-800 text-gray-300 rounded text-[9px] uppercase",
                    "{config.method}"
                }
                span { class: "truncate", "{url_short}" }
            }
            div {
                class: "flex items-center gap-2 mt-0.5 text-[10px]",
                span { class: "text-gray-500", "tool: " }
                span { class: "text-gray-300 font-mono", "{config.tool_name}" }
                span { class: "text-gray-700", "·" }
                span { class: "text-gray-500", "{auth}" }
                {cred}
            }
        }
    }
}

#[component]
fn McpRowBody(config: McpIntegrationConfig) -> Element {
    let (status_label, status_color) = match config.status {
        McpStatus::Connecting => ("connecting", "#60a5fa"),
        McpStatus::Connected => ("connected", "#34d399"),
        McpStatus::Disconnected => ("disconnected", "#9ca3af"),
        McpStatus::Error => ("error", "#f87171"),
    };
    let kind = match config.server_kind {
        crate::models::McpServerKind::Stdio => "stdio",
        crate::models::McpServerKind::Http => "http",
        crate::models::McpServerKind::Sse => "sse",
    };
    let target_short = truncate_text(&config.server_target, 56);
    let tools_count = config.available_tools.len();
    let tools_summary = if tools_count == 0 {
        "no tools yet".to_string()
    } else if tools_count == 1 {
        "1 tool".to_string()
    } else {
        format!("{tools_count} tools")
    };
    let pulse_class = if matches!(config.status, McpStatus::Connecting) {
        "animate-pulse"
    } else {
        ""
    };
    rsx! {
        div {
            class: "flex flex-col gap-0.5 text-[10px] text-gray-400 font-mono",
            div {
                class: "flex items-center gap-1.5",
                span {
                    class: "px-1 py-0.5 bg-gray-800 text-gray-300 rounded text-[9px] uppercase",
                    "{kind}"
                }
                span { class: "truncate", "{target_short}" }
            }
            div {
                class: "flex items-center gap-2 mt-0.5 text-[10px]",
                div {
                    class: "flex items-center gap-1 {pulse_class}",
                    div {
                        class: "w-1.5 h-1.5 rounded-full",
                        style: "background-color: {status_color};",
                    }
                    span { class: "text-gray-400", "{status_label}" }
                }
                span { class: "text-gray-700", "·" }
                span { class: "text-gray-500", "{tools_summary}" }
            }
            if let Some(err) = config.last_error.as_ref() {
                div {
                    class: "mt-0.5 text-[10px] text-red-400/80 truncate",
                    title: "{err}",
                    "{err}"
                }
            }
        }
    }
}

#[component]
fn ScheduleRowBody(config: ScheduleConfig) -> Element {
    let next = config
        .next_fire_at
        .filter(|_| config.enabled)
        .map(|t| relative_future(t as f64))
        .unwrap_or_else(|| {
            if !config.enabled {
                "paused".to_string()
            } else {
                "—".to_string()
            }
        });
    let last = config
        .last_fire_at
        .map(|t| relative_time(t as f64))
        .unwrap_or_else(|| "never".to_string());
    let msg_short = truncate_text(&config.message, 64);
    rsx! {
        div {
            class: "flex flex-col gap-0.5 text-[10px] text-gray-400 font-mono",
            div {
                class: "flex items-center gap-1.5",
                span {
                    class: "px-1 py-0.5 bg-purple-900/40 text-purple-300 rounded text-[9px] uppercase",
                    "schedule"
                }
                span { class: "text-gray-300", "{config.cron}" }
                span { class: "text-gray-700", "·" }
                span { class: "text-gray-500", "next {next}" }
            }
            div {
                class: "mt-0.5 text-[10px] text-gray-500 truncate italic",
                "\u{201C}{msg_short}\u{201D}"
            }
            div {
                class: "mt-0.5 text-[10px] text-gray-600",
                "last fired {last}"
            }
        }
    }
}

#[component]
fn WebhookRowBody(config: WebhookConfig) -> Element {
    let last = config
        .last_received_at
        .map(|t| relative_time(t as f64))
        .unwrap_or_else(|| "never".to_string());
    let secret_label = if config.shared_secret_set {
        "secret \u{2713}"
    } else {
        "no secret"
    };
    let secret_class = if config.shared_secret_set {
        "text-emerald-400"
    } else {
        "text-gray-500"
    };
    rsx! {
        div {
            class: "flex flex-col gap-0.5 text-[10px] text-gray-400 font-mono",
            div {
                class: "flex items-center gap-1.5",
                span {
                    class: "px-1 py-0.5 bg-cyan-900/40 text-cyan-300 rounded text-[9px] uppercase",
                    "webhook"
                }
                span { class: "text-gray-300 truncate", "{config.url}" }
            }
            div {
                class: "flex items-center gap-2 mt-0.5 text-[10px]",
                if let Some(prefix) = config.context_prefix.as_ref() {
                    span { class: "text-gray-500", "prefix: " }
                    span { class: "text-gray-400 italic", "\u{201C}{prefix}\u{201D}" }
                    span { class: "text-gray-700", "·" }
                }
                span { class: "{secret_class}", "{secret_label}" }
                span { class: "text-gray-700", "·" }
                span { class: "text-gray-500", "last hit {last}" }
            }
        }
    }
}

fn cred_status_pill(status: CredentialStatus) -> Element {
    match status {
        CredentialStatus::Set => rsx! {
            span {
                class: "text-emerald-400",
                "cred \u{2713}"
            }
        },
        CredentialStatus::Missing => rsx! {
            span {
                class: "text-amber-300",
                title: "Credential not set — agent calls will fail. Phase 2: add inline 'Set credential' button.",
                "cred missing"
            }
        },
        CredentialStatus::NotApplicable => rsx! { span { class: "hidden", "" } },
    }
}

struct ProvenanceLabel {
    label: String,
    color: Option<String>,
}

fn resolve_provenance(
    integration: &Integration,
    this_agent_id: &str,
    users: &UsersState,
    graph: &GraphState,
) -> ProvenanceLabel {
    if let Some(user) = integration.created_by.as_ref() {
        // User-created. Try to resolve a richer name + color via UsersState; fall
        // back to the embedded display_name if the user isn't in the registry yet.
        let known = users.users.values().find(|u| u.id == user.id);
        let name = known
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| user.display_name.clone());
        let color = user_color(&user.id).to_string();
        return ProvenanceLabel {
            label: format!("by @{name}"),
            color: Some(color),
        };
    }

    if let Some(agent_id) = integration.created_by_agent.as_ref() {
        if agent_id == this_agent_id {
            return ProvenanceLabel {
                label: "by this agent".to_string(),
                color: None,
            };
        }
        // Try to resolve another agent's title via GraphState.
        if let Some(node) = graph.nodes.get(agent_id) {
            let short = agent_id.chars().take(8).collect::<String>();
            return ProvenanceLabel {
                label: format!("by {} ({})", node.title, short),
                color: None,
            };
        }
        // Unknown agent — show truncated UUID.
        let short = agent_id.chars().take(8).collect::<String>();
        return ProvenanceLabel {
            label: format!("by agent {short}\u{2026}"),
            color: None,
        };
    }

    ProvenanceLabel {
        label: "shared".to_string(),
        color: None,
    }
}
