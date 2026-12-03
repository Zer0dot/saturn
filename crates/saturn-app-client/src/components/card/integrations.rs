//! Integrations tab body.
//!
//! Reads `IntegrationsState` (per-agent cache); SSE invalidation bumps a
//! per-agent counter to trigger refetch; edit modal lazy-fetches detail.
//! HTTP is the only authoring path — schedules/webhooks are read-only,
//! created via self-tools (`create_schedule`, `create_inbound_webhook`).

use dioxus::prelude::*;

use crate::components::card::ephemeral_forks::EphemeralForksSection;
use crate::components::integrations::http_form::HttpFormModal;
use crate::components::integrations::mcp_form::McpDetailModal;
use crate::components::integrations::row_menu::RowKebabMenu;
use crate::components::integrations::schedule_form::ScheduleDetailModal;
use crate::components::integrations::watcher_form::WatcherDetailModal;
use crate::helpers::color::user_color;
use crate::helpers::format::relative_time;
use crate::helpers::hooks::{call_if_mounted, use_mounted, use_tick};
use crate::helpers::schedule::human_readable_schedule;
use crate::helpers::watcher::human_readable_watcher;
use crate::models::{
    GraphState, Integration, IntegrationKind, IntegrationScope, IntegrationSummary,
    IntegrationsState, ToastKind, ToastState, UsersState,
};
use crate::net::api;

#[component]
pub fn IntegrationsView(agent_id: String) -> Element {
    let _tick = use_tick(10_000);
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let mut current_agent = use_signal(String::new);
    let mut loaded = use_signal(|| false);
    let mut error = use_signal(|| Option::<String>::None);
    let mut last_invalidation = use_signal(|| 0u64);

    // Modal state, kind-routed. http_modal: Some(None)=Add, Some(Some(d))=Edit;
    // schedule/mcp/watcher_modal: Some(detail) = read-only view.
    let mut http_modal = use_signal(|| Option::<Option<Integration>>::None);
    let mut schedule_modal = use_signal(|| Option::<Integration>::None);
    let mut mcp_modal = use_signal(|| Option::<Integration>::None);
    let mut watcher_modal = use_signal(|| Option::<Integration>::None);

    // Reset on agent change.
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        loaded.set(false);
        error.set(None);
        http_modal.set(None);
        schedule_modal.set(None);
        mcp_modal.set(None);
        watcher_modal.set(None);
        last_invalidation.set(
            integrations
                .read()
                .invalidations
                .get(&agent_id)
                .copied()
                .unwrap_or(0),
        );
    }

    // SSE-driven invalidation: bump triggers refetch.
    let aid_invalidation = agent_id.clone();
    use_effect(move || {
        let current = integrations
            .read()
            .invalidations
            .get(&aid_invalidation)
            .copied()
            .unwrap_or(0);
        if current > last_invalidation() {
            last_invalidation.set(current);
            loaded.set(false);
        }
    });

    // Re-runs on loaded()->false; list omits per-kind detail, fetched per row.
    let _fetch = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || loaded() {
                return;
            }
            match api::fetch_integrations(&id).await {
                Ok(list) => {
                    let detail_ids: Vec<String> = list
                        .iter()
                        .filter(|s| {
                            matches!(
                                s.kind,
                                IntegrationKind::Schedule
                                    | IntegrationKind::Mcp
                                    | IntegrationKind::Watcher
                            )
                        })
                        .map(|s| s.id.clone())
                        .collect();
                    integrations.write().put_summaries(id.clone(), list);
                    loaded.set(true);
                    error.set(None);
                    for int_id in detail_ids {
                        let aid = id.clone();
                        let mut integrations = integrations;
                        wasm_bindgen_futures::spawn_local(async move {
                            match api::fetch_integration_detail(&aid, &int_id).await {
                                Ok(d) => {
                                    integrations.write().put_detail(d);
                                }
                                Err(e) => {
                                    // avoids stuck "loading schedule…" on failure
                                    crate::helpers::errors::report_api_error(
                                        &mut toasts,
                                        &format!("Load integration {int_id}"),
                                        e,
                                    );
                                }
                            }
                        });
                    }
                }
                Err(e) => {
                    crate::helpers::errors::report_api_error(&mut toasts, "Load integrations", &e);
                    error.set(Some(e));
                    loaded.set(true);
                }
            }
        }
    });

    let list = integrations
        .read()
        .summaries
        .get(&agent_id)
        .cloned()
        .unwrap_or_default();
    let is_loading = !loaded();
    let err = error.read().clone();

    let http: Vec<IntegrationSummary> = list
        .iter()
        .filter(|s| s.kind == IntegrationKind::Http)
        .cloned()
        .collect();
    let mcp: Vec<IntegrationSummary> = list
        .iter()
        .filter(|s| s.kind == IntegrationKind::Mcp)
        .cloned()
        .collect();
    let triggers: Vec<IntegrationSummary> = list
        .iter()
        .filter(|s| {
            matches!(
                s.kind,
                IntegrationKind::Schedule | IntegrationKind::Webhook | IntegrationKind::Watcher
            )
        })
        .cloned()
        .collect();

    let all_empty = list.is_empty();

    let open_add = use_callback(move |_: ()| {
        http_modal.set(Some(None));
    });

    rsx! {
        div {
            class: "h-full overflow-y-auto px-3 py-2 text-xs text-gray-200",

            div {
                class: if is_loading && err.is_none() {
                    "py-4 text-center text-gray-500"
                } else {
                    "hidden"
                },
                "Loading integrations…"
            }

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
                    class: "text-[11px] text-gray-500 leading-relaxed max-w-xs mx-auto mb-3",
                    "Try telling this agent: \u{201C}Set up a Slack integration so you can post to #notifications.\u{201D} It'll register the integration itself."
                }
                button {
                    class: "text-[11px] px-3 py-1.5 bg-gold hover:bg-amber text-bg font-semibold rounded transition-colors",
                    onclick: move |_| open_add(()),
                    "Add HTTP integration manually"
                }
            }

            div {
                class: if !is_loading && err.is_none() && !all_empty { "" } else { "hidden" },

                IntegrationSection {
                    title: "HTTP".to_string(),
                    entries: http,
                    this_agent_id: agent_id.clone(),
                    empty_label: "No HTTP integrations".to_string(),
                    show_add: true,
                    on_add: move |_| open_add(()),
                    on_edit_click: move |detail: Integration| route_open_modal(detail, http_modal, schedule_modal, mcp_modal, watcher_modal),
                }
                IntegrationSection {
                    title: "MCP".to_string(),
                    entries: mcp,
                    this_agent_id: agent_id.clone(),
                    empty_label: "No MCP integrations".to_string(),
                    show_add: false,
                    on_add: move |_| {},
                    on_edit_click: move |detail: Integration| route_open_modal(detail, http_modal, schedule_modal, mcp_modal, watcher_modal),
                }
                IntegrationSection {
                    title: "Triggers".to_string(),
                    entries: triggers,
                    this_agent_id: agent_id.clone(),
                    empty_label: "No schedules or webhooks".to_string(),
                    show_add: false,
                    on_add: move |_| {},
                    on_edit_click: move |detail: Integration| route_open_modal(detail, http_modal, schedule_modal, mcp_modal, watcher_modal),
                }
            }

            // Outside the loaded gate so live forks show even with zero integrations.
            EphemeralForksSection { agent_id: agent_id.clone() }

            if let Some(state) = http_modal.read().clone() {
                HttpFormModal {
                    agent_id: agent_id.clone(),
                    existing: state,
                    on_close: move |_| http_modal.set(None),
                }
            }

            if let Some(detail) = schedule_modal.read().clone() {
                ScheduleDetailModal {
                    integration: detail,
                    on_close: move |_| schedule_modal.set(None),
                }
            }

            if let Some(detail) = mcp_modal.read().clone() {
                McpDetailModal {
                    integration: detail,
                    on_close: move |_| mcp_modal.set(None),
                }
            }

            if let Some(detail) = watcher_modal.read().clone() {
                WatcherDetailModal {
                    integration: detail,
                    on_close: move |_| watcher_modal.set(None),
                }
            }
        }
    }
}

/// Routes to the modal for an integration kind (webhook falls back to the
/// HTTP form; no dedicated detail view yet).
fn route_open_modal(
    detail: Integration,
    mut http_modal: Signal<Option<Option<Integration>>>,
    mut schedule_modal: Signal<Option<Integration>>,
    mut mcp_modal: Signal<Option<Integration>>,
    mut watcher_modal: Signal<Option<Integration>>,
) {
    match detail.kind {
        IntegrationKind::Schedule => schedule_modal.set(Some(detail)),
        IntegrationKind::Mcp => mcp_modal.set(Some(detail)),
        IntegrationKind::Watcher => watcher_modal.set(Some(detail)),
        _ => http_modal.set(Some(Some(detail))),
    }
}

#[component]
fn IntegrationSection(
    title: String,
    entries: Vec<IntegrationSummary>,
    this_agent_id: String,
    empty_label: String,
    show_add: bool,
    on_add: EventHandler<()>,
    on_edit_click: EventHandler<crate::models::Integration>,
) -> Element {
    let is_empty = entries.is_empty();
    rsx! {
        div {
            class: "mb-4",
            div {
                class: "flex items-center justify-between mb-1.5 px-1",
                div {
                    class: "text-[10px] uppercase tracking-wider text-gray-500 font-semibold",
                    "{title}"
                }
                if show_add {
                    button {
                        class: "text-[10px] px-1.5 py-0.5 bg-gray-800 hover:bg-gray-700 border border-gray-700 rounded text-gray-300",
                        onclick: move |_| on_add.call(()),
                        "+"
                    }
                }
            }
            div {
                class: if is_empty { "text-[11px] text-gray-600 italic px-2 py-1" } else { "hidden" },
                "{empty_label}"
            }
            for entry in entries {
                IntegrationRow {
                    key: "{entry.id}",
                    summary: entry,
                    this_agent_id: this_agent_id.clone(),
                    on_edit_click: on_edit_click,
                }
            }
        }
    }
}

#[component]
fn IntegrationRow(
    summary: IntegrationSummary,
    this_agent_id: String,
    on_edit_click: EventHandler<crate::models::Integration>,
) -> Element {
    let users = use_context::<Signal<UsersState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    // Inline test-result pill state for HTTP rows.
    let mut test_status = use_signal(|| Option::<TestPill>::None);
    let mounted = use_mounted();

    let provenance = resolve_provenance(&summary, &this_agent_id, &users.read(), &graph.read());

    let (scope_label, scope_class) = match summary.scope {
        IntegrationScope::SelfOnly => ("self-only", "text-gray-500 bg-gray-800"),
        IntegrationScope::Shared => ("shared", "text-emerald-400 bg-emerald-900/30"),
        IntegrationScope::PendingReview => ("under review", "text-amber-300 bg-amber-900/30"),
    };

    // Kind tags use the Saturn palette (rust/gold/amber/sky/mute).
    let (kind_label, kind_class) = match summary.kind {
        IntegrationKind::Http => ("http", "bg-gray-800 text-mute"),
        IntegrationKind::Mcp => ("mcp", "bg-gray-800 text-cream"),
        IntegrationKind::Schedule => ("schedule", "bg-rust/20 text-gold"),
        IntegrationKind::Webhook => ("webhook", "bg-sky/15 text-sky"),
        IntegrationKind::Watcher => ("watcher", "bg-amber/15 text-amber"),
    };

    let status_pill = render_status_pill(&summary);

    let aid_edit = summary.agent_id.clone();
    let id_edit = summary.id.clone();
    // Callback bridges kebab's EventHandler<()> and onclick's Fn(MouseEvent).
    let open_edit = use_callback(move |_: ()| {
        let aid = aid_edit.clone();
        let id = id_edit.clone();
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_integration_detail(&aid, &id).await {
                Ok(detail) => {
                    integrations.write().put_detail(detail.clone());
                    call_if_mounted(&mounted, on_edit_click, detail);
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Failed to load: {e}"));
                }
            }
        });
    });

    let aid_remove = summary.agent_id.clone();
    let id_remove = summary.id.clone();
    let name_remove = summary.name.clone();
    let on_remove = move |_| {
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(&format!(
                    "Remove integration \u{201C}{name_remove}\u{201D}? This cannot be undone."
                ))
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        let aid = aid_remove.clone();
        let id = id_remove.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_integration(&aid, &id).await {
                Ok(()) => {
                    let mut s = integrations.write();
                    s.forget(&id);
                    s.invalidate_agent(&aid);
                    drop(s);
                    toasts
                        .write()
                        .push(ToastKind::Success, "Integration removed");
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Remove failed: {e}"));
                }
            }
        });
    };

    let aid_test = summary.agent_id.clone();
    let id_test = summary.id.clone();
    let on_test = move |_| {
        test_status.set(Some(TestPill::Pending));
        let aid = aid_test.clone();
        let id = id_test.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::test_http_integration(&aid, &id, None).await {
                Ok(resp) => {
                    if resp.ok {
                        if let Ok(mut s) = test_status.try_write() {
                            *s = Some(TestPill::Ok(resp.status.unwrap_or(0)));
                        }
                    } else {
                        let msg = resp
                            .error
                            .or_else(|| resp.status.map(|s| format!("HTTP {s}")))
                            .unwrap_or_else(|| "failed".to_string());
                        if let Ok(mut s) = test_status.try_write() {
                            *s = Some(TestPill::Err(msg));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = test_status.try_write() {
                        *s = Some(TestPill::Err(e));
                    }
                }
            }
        });
    };

    let summary_for_body = summary.clone();
    let id_short = short_id(&summary.id);

    rsx! {
        div {
            class: "mb-1.5 px-2 py-1.5 bg-gray-850/50 border border-gray-800 rounded hover:border-gray-700 cursor-pointer",
            style: "background-color: rgba(31,41,55,0.4);",
            onclick: move |_| open_edit(()),

            div {
                class: "flex items-center gap-2 mb-1",
                span {
                    class: "px-1 py-0.5 rounded text-[9px] uppercase {kind_class}",
                    "{kind_label}"
                }
                div {
                    class: "text-[12px] font-medium text-gray-100 truncate flex-1",
                    "{summary.name}"
                }
                div {
                    class: "shrink-0 text-[9px] px-1.5 py-0.5 rounded uppercase tracking-wide {scope_class}",
                    "{scope_label}"
                }
                RowKebabMenu {
                    kind: summary.kind,
                    on_edit: move |_| open_edit(()),
                    on_test: on_test,
                    on_remove: on_remove,
                }
            }

            // Schedules show cached cron/next-fire; other kinds keep the status pill.
            {row_body(&summary_for_body, status_pill, test_status.read().clone(), integrations)}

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
                span { "{relative_time(summary.created_at as f64)}" }
                span { class: "text-gray-700", "·" }
                // First 8 chars match runtime log's integration_id=…; full id in tooltip.
                span {
                    class: "font-mono text-gray-400",
                    title: "{summary.id}",
                    "{id_short}"
                }
            }
        }
    }
}

/// Per-kind row body: schedules/watchers show a headline + message preview
/// from cached detail; HTTP/MCP/Webhook keep the status-pill row.
fn row_body(
    summary: &IntegrationSummary,
    status_pill: Element,
    test_pill: Option<TestPill>,
    integrations: Signal<IntegrationsState>,
) -> Element {
    if summary.kind == IntegrationKind::Schedule {
        let detail = integrations.read().details.get(&summary.id).cloned();
        return render_schedule_body(detail);
    }
    if summary.kind == IntegrationKind::Watcher {
        let detail = integrations.read().details.get(&summary.id).cloned();
        return render_watcher_body(detail);
    }
    rsx! {
        div {
            class: "flex items-center gap-2 text-[10px]",
            {status_pill}
            if let Some(pill) = test_pill {
                {render_test_pill(&pill)}
            }
        }
    }
}

fn render_schedule_body(detail: Option<Integration>) -> Element {
    let Some(integration) = detail else {
        return rsx! {
            div { class: "text-[10px] text-gray-500 italic", "loading schedule…" }
        };
    };
    let crate::models::IntegrationConfig::Schedule(ref cfg) = integration.config else {
        return rsx! {};
    };

    let primary = human_readable_schedule(&integration);
    let message_preview = crate::helpers::format::truncate_text(&cfg.message, 60);

    rsx! {
        div {
            class: "text-[10px] text-gray-100",
            "{primary}"
        }
        if !cfg.message.is_empty() {
            div {
                class: "mt-0.5 text-[10px] text-gray-500 truncate",
                "\u{201C}{message_preview}\u{201D}"
            }
        }
    }
}

fn render_watcher_body(detail: Option<Integration>) -> Element {
    let Some(integration) = detail else {
        return rsx! {
            div { class: "text-[10px] text-gray-500 italic", "loading watcher…" }
        };
    };
    let crate::models::IntegrationConfig::Watcher(ref cfg) = integration.config else {
        return rsx! {};
    };

    let primary = human_readable_watcher(&integration);
    let preview = crate::helpers::format::truncate_text(&cfg.on_fire_message, 60);

    rsx! {
        div {
            class: "text-[10px] text-gray-100",
            "{primary}"
        }
        if !cfg.on_fire_message.is_empty() {
            div {
                class: "mt-0.5 text-[10px] text-gray-500 truncate",
                "\u{201C}{preview}\u{201D}"
            }
        }
    }
}

#[derive(Clone, PartialEq)]
enum TestPill {
    Pending,
    Ok(u16),
    Err(String),
}

fn render_test_pill(pill: &TestPill) -> Element {
    match pill {
        TestPill::Pending => rsx! {
            span { class: "text-sky animate-pulse", "testing…" }
        },
        TestPill::Ok(status) => rsx! {
            span { class: "text-good", "test ok ({status})" }
        },
        TestPill::Err(msg) => {
            let truncated = crate::helpers::format::truncate_text(msg, 40).to_string();
            rsx! {
                span { class: "text-hot", title: "{msg}", "test failed: {truncated}" }
            }
        }
    }
}

/// Render the kind-aware status pill from the summary's `status` string.
fn render_status_pill(summary: &IntegrationSummary) -> Element {
    let s = summary.status.as_str();
    let (label, class, tooltip) = match (summary.kind, s) {
        (IntegrationKind::Http, "set") => ("cred \u{2713}", "text-good", ""),
        (IntegrationKind::Http, "missing") => (
            "cred missing",
            "text-amber",
            "An agent will prompt for this when first calling the tool",
        ),
        (IntegrationKind::Http, "n_a") => return rsx! {},
        (IntegrationKind::Mcp, "connecting") => ("connecting", "text-sky animate-pulse", ""),
        (IntegrationKind::Mcp, "connected") => ("connected", "text-good", ""),
        (IntegrationKind::Mcp, "disconnected") => ("disconnected", "text-mute", ""),
        (IntegrationKind::Mcp, "error") => ("error", "text-hot", ""),
        (IntegrationKind::Mcp, "needs_authorization") => (
            "authorize",
            "text-amber",
            "Open this integration and click Authorize to sign in",
        ),
        (IntegrationKind::Mcp, "pending_credentials") => {
            ("waiting for credentials", "text-amber", "")
        }
        (IntegrationKind::Watcher, "idle") => ("idle", "text-mute", ""),
        (IntegrationKind::Watcher, "enabled") => ("enabled", "text-good", ""),
        (IntegrationKind::Watcher, "errors") => ("errors", "text-amber", ""),
        (IntegrationKind::Watcher, "disabled") => ("paused", "text-mute", ""),
        _ => (s, "text-gray-500", ""),
    };
    if tooltip.is_empty() {
        rsx! { span { class: "{class}", "{label}" } }
    } else {
        rsx! { span { class: "{class}", title: "{tooltip}", "{label}" } }
    }
}

struct ProvenanceLabel {
    label: String,
    color: Option<String>,
}

fn resolve_provenance(
    summary: &IntegrationSummary,
    this_agent_id: &str,
    users: &UsersState,
    graph: &GraphState,
) -> ProvenanceLabel {
    if let Some(user) = summary.created_by.as_ref() {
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

    if let Some(agent_id) = summary.created_by_agent.as_ref() {
        if agent_id == this_agent_id {
            return ProvenanceLabel {
                label: "by this agent".to_string(),
                color: None,
            };
        }
        if let Some(node) = graph.nodes.get(agent_id) {
            let short = agent_id.chars().take(8).collect::<String>();
            return ProvenanceLabel {
                label: format!("by {} ({})", node.title, short),
                color: None,
            };
        }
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

/// First 8 chars of an integration UUID, enough to match a runtime log line.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_takes_first_eight_chars() {
        assert_eq!(short_id("d1d9ac76-572b-4042-ba8d-234a84c53767"), "d1d9ac76");
    }

    #[test]
    fn short_id_handles_shorter_input() {
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(""), "");
    }

    #[test]
    fn a_remote_server_awaiting_a_grant_shows_an_authorize_badge() {
        let summary: IntegrationSummary = serde_json::from_value(serde_json::json!({
            "id": "i1", "agent_id": "a1", "kind": "mcp", "name": "linear",
            "scope": "self_only", "created_at": 0, "status": "needs_authorization"
        }))
        .unwrap();
        let mut dom = VirtualDom::new_with_props(
            |summary: IntegrationSummary| render_status_pill(&summary),
            summary,
        );
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains(">authorize<"), "{html}");
        assert!(html.contains("click Authorize"), "{html}");
    }
}
