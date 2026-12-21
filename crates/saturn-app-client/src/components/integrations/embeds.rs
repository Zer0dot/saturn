use std::collections::HashMap;

use dioxus::prelude::*;

use super::mcp_form::McpAuthorize;
use crate::models::{
    CurrentUserState, EmbedInvalidations, HistoryStreamState, IntegrationEmbed, IntegrationsState,
    McpStatus, UiState,
};
use crate::net::api;

#[derive(Clone, Debug, PartialEq)]
struct ReadScope {
    agent: String,
    user: String,
    canvas: &'static str,
    session: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EmbedSnapshot {
    scope: ReadScope,
    revision: u64,
    rows: HashMap<String, IntegrationEmbed>,
}

pub(crate) fn use_embed_lookup(
    agent_with_references: Memo<Option<String>>,
) -> Memo<Option<EmbedSnapshot>> {
    let ui = use_context::<Signal<UiState>>();
    let user = use_context::<Signal<CurrentUserState>>();
    let history = use_context::<Signal<HistoryStreamState>>();
    let integrations = use_context::<Signal<IntegrationsState>>();
    // History is written per streamed event; only its connected epoch matters.
    let session = use_memo(move || {
        let stream = history.read();
        stream.connected.then_some(stream.session_epoch)
    });
    let scope = use_memo(move || {
        let session = session()?;
        let agent = agent_with_references()?;
        if ui.read().selected_node.as_deref() != Some(&agent) || agent.starts_with("local-") {
            return None;
        }
        let user = user.read().user.as_ref()?.id.clone();
        Some(ReadScope {
            agent,
            user,
            canvas: saturn_app_client::canvas::prefix(),
            session,
        })
    });
    let revision = use_memo(move || integrations.read().embeds.revision);
    // A same-scope refresh must not drop unrelated rows and their local consent links.
    let mut loaded = use_signal(|| None::<EmbedSnapshot>);
    let _request = use_resource(move || {
        let expected = scope();
        let read_revision = revision();
        async move {
            if loaded
                .peek()
                .as_ref()
                .is_some_and(|snapshot| Some(&snapshot.scope) != expected.as_ref())
            {
                loaded.set(None);
            }
            let Some(expected) = expected else { return };
            let result = api::fetch_integration_embeds(&expected.agent).await;
            if scope.peek().as_ref() == Some(&expected) && *revision.peek() == read_revision {
                // A completed failure may revoke access; only keep rows while awaiting a read.
                loaded.set(result.ok().map(|rows| EmbedSnapshot {
                    scope: expected,
                    revision: read_revision,
                    rows: rows.into_iter().map(|row| (row.id.clone(), row)).collect(),
                }));
            }
        }
    });
    use_memo(move || {
        let expected = scope.read();
        let loaded = loaded.read();
        current_snapshot(
            loaded.as_ref()?,
            expected.as_ref()?,
            &integrations.read().embeds,
        )
    })
}

fn current_snapshot(
    snapshot: &EmbedSnapshot,
    scope: &ReadScope,
    invalidations: &EmbedInvalidations,
) -> Option<EmbedSnapshot> {
    if &snapshot.scope != scope {
        return None;
    }
    let mut current = snapshot.clone();
    current
        .rows
        .retain(|id, _| invalidations.row_is_current(id, &scope.agent, snapshot.revision));
    Some(current)
}

impl EmbedSnapshot {
    fn linked_rows<'a>(&'a self, ids: &'a [String]) -> Vec<&'a IntegrationEmbed> {
        let mut seen = std::collections::HashSet::new();
        ids.iter()
            .filter(|id| seen.insert(id.as_str()))
            .filter_map(|id| self.rows.get(id))
            .collect()
    }
}

#[component]
pub(crate) fn IntegrationEmbeds(
    integration_ids: Vec<String>,
    lookup: Memo<Option<EmbedSnapshot>>,
) -> Element {
    let mut expanded = use_signal(|| false);
    let lookup = lookup.read();
    let Some(snapshot) = lookup.as_ref() else {
        return rsx! {};
    };
    let linked = snapshot.linked_rows(&integration_ids);
    if linked.is_empty() {
        return rsx! {};
    }
    let more = linked.len().saturating_sub(3);
    let open = expanded();
    let shown = if open {
        linked.len()
    } else {
        linked.len().min(3)
    };
    let agent_id = &snapshot.scope.agent;
    rsx! {
        section { aria_label: "Integrations", class: "max-w-xs grid gap-1",
            for row in &linked[..shown] {
                IntegrationEmbedRow { key: "{row.id}", row: (*row).clone(), agent_id: agent_id.clone() }
            }
            if more > 0 {
                button { class: "self-start text-left text-xs text-gray-400 py-1 hover:text-gray-200",
                    r#type: "button", aria_expanded: open, onclick: move |_| expanded.toggle(),
                    if open { "Show less" } else { "+{more} more" }
                }
            }
        }
    }
}

#[component]
fn IntegrationEmbedRow(row: IntegrationEmbed, agent_id: String) -> Element {
    let kind = match row.kind.as_str() {
        "mcp" => "MCP",
        "http" => "HTTP",
        "schedule" => "Schedule",
        "webhook" => "Webhook",
        "watcher" => "Watcher",
        other => other,
    };
    let status = saturn_app_client::surfaces::settings::integration_status_label(&row.status);
    let authorize = can_authorize(&row);
    rsx! {
        div { class: "rounded border border-gray-800 px-2 py-1.5 flex flex-wrap items-baseline gap-2 text-xs",
            span { class: "min-w-0 break-all font-medium text-gray-100", "{row.name}" }
            span { class: "text-gray-400", "{kind} · {status}" }
            if authorize {
                McpAuthorize { integration_id: row.id.clone(), name: row.name.clone(), status: McpStatus::NeedsAuthorization, agent_id: Some(agent_id) }
            }
        }
    }
}

fn can_authorize(row: &IntegrationEmbed) -> bool {
    row.can_authorize && row.kind == "mcp" && row.status == "needs_authorization"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> IntegrationEmbed {
        IntegrationEmbed {
            id: id.into(),
            name: id.into(),
            kind: "mcp".into(),
            status: "connected".into(),
            can_authorize: false,
        }
    }

    fn snapshot() -> EmbedSnapshot {
        EmbedSnapshot {
            scope: ReadScope {
                agent: "a".into(),
                user: "u".into(),
                canvas: "/c/alpha",
                session: 1,
            },
            revision: 1,
            rows: [row("x"), row("y"), row("unrelated")]
                .into_iter()
                .map(|row| (row.id.clone(), row))
                .collect(),
        }
    }

    #[test]
    fn trusted_ids_intersect_canonical_rows_in_history_order_without_duplicates() {
        let ids = ["y", "unavailable", "y", "x"].map(str::to_owned);
        let snapshot = snapshot();
        assert_eq!(snapshot.linked_rows(&ids), [&row("y"), &row("x")]);
    }

    #[test]
    fn waiting_status_never_grants_authorize_without_server_eligibility() {
        let mut waiting: IntegrationEmbed = serde_json::from_value(serde_json::json!({
            "id":"x", "name":"Synthetic", "kind":"mcp", "status":"needs_authorization"
        }))
        .unwrap();
        assert!(!can_authorize(&waiting));
        waiting.can_authorize = true;
        assert!(can_authorize(&waiting));
        waiting.status = "connected".into();
        assert!(!can_authorize(&waiting));
    }

    #[test]
    fn prior_agent_canvas_or_session_cannot_supply_embeds() {
        let snapshot = snapshot();
        let scope = &snapshot.scope;
        let invalidations = EmbedInvalidations::default();
        assert_eq!(
            current_snapshot(&snapshot, scope, &invalidations),
            Some(snapshot.clone())
        );
        for stale in [
            ReadScope {
                agent: "b".into(),
                ..scope.clone()
            },
            ReadScope {
                canvas: "/c/beta",
                ..scope.clone()
            },
            ReadScope {
                user: "v".into(),
                ..scope.clone()
            },
            ReadScope {
                session: 2,
                ..scope.clone()
            },
        ] {
            assert_eq!(current_snapshot(&snapshot, &stale, &invalidations), None);
        }
    }

    #[test]
    fn pending_refresh_hides_only_rows_invalidated_since_the_snapshot() {
        let snapshot = snapshot();
        let scope = &snapshot.scope;
        let mut invalidations = EmbedInvalidations::default();
        invalidations.invalidate(None, None);
        invalidations.invalidate(Some("x"), None);
        invalidations.invalidate(Some("y"), Some("other-agent"));
        let pending = current_snapshot(&snapshot, scope, &invalidations).unwrap();
        assert!(!pending.rows.contains_key("x"));
        assert_eq!(pending.rows["y"], snapshot.rows["y"]);
        assert_eq!(pending.rows["unrelated"], snapshot.rows["unrelated"]);
        invalidations.invalidate(Some("y"), Some(&scope.agent));
        assert_eq!(
            current_snapshot(&snapshot, scope, &invalidations)
                .unwrap()
                .rows
                .len(),
            1
        );
        invalidations.invalidate(None, None);
        assert!(current_snapshot(&snapshot, scope, &invalidations)
            .unwrap()
            .rows
            .is_empty());
    }
}
