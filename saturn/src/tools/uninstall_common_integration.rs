//! `uninstall_common_integration` agent tool.
//!
//! Atomic teardown of a catalog-installed integration: removes every half
//! (mcp / watcher / http) sharing a `name_prefix` in one transaction and reaps
//! the credentials they referenced (refcount-safe). Without an atomic
//! uninstall, agents delete one half at a time, strand the shared credential,
//! and then trip the install pre-flight on the surviving half — the chain that
//! produced the credential-drift bug.

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::reap_unreferenced_credentials_for_integration;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("uninstall_common_integration")
        .with_description(
            "Remove a catalog-installed integration and all its halves (watcher + tool) at \
             once, cleaning up the shared credential. Pass the `name_prefix` it was installed \
             under (the default was the slug, e.g. `telegram`). Prefer this over deleting \
             halves one by one.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name_prefix": {
                    "type": "string",
                    "description": "Prefix the integration was installed under (default = slug, e.g. `telegram`). Halves are titled `<prefix>`, `<prefix>-watcher`, `<prefix>-tool`."
                }
            },
            "required": ["name_prefix"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let name_prefix = match args.get("name_prefix").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return ToolResult::Error("Missing or empty 'name_prefix'".into()),
    };

    // Caller can only uninstall integrations attached to it — `get_integrations_for_agent`
    // returns exactly those, so filtering by title is also the authorization boundary.
    let attached = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    let titles = [
        name_prefix.to_string(),
        format!("{}-watcher", name_prefix),
        format!("{}-tool", name_prefix),
    ];
    let halves: Vec<db::Integration> = attached
        .into_iter()
        .filter(|i| titles.contains(&i.title))
        .collect();

    if halves.is_empty() {
        return ToolResult::Error(format!(
            "No catalog integration named '{0}' is attached to you (looked for '{0}', \
             '{0}-watcher', '{0}-tool'). Use list_watchers / list_http_integrations to see \
             what you have.",
            name_prefix
        ));
    }

    let ids: Vec<String> = halves.iter().map(|i| i.id.clone()).collect();
    if let Err(e) = db::delete_integrations_atomic(ctx.pool, &ids).await {
        return ToolResult::Error(format!("DB error during uninstall: {}", e));
    }

    // Cancel any watcher half's in-flight poll so its subprocess tree is reaped
    // now, not after timeout_seconds. This is the catalog teardown path (e.g.
    // Telegram), the most common watcher delete — without this the long-poll
    // curl survives the uninstall.
    for h in &halves {
        if h.kind == "watcher" {
            ctx.watcher_runtime.cancel(&h.id);
        }
    }

    // All halves are gone now, so a shared credential is unreferenced and gets
    // reaped. Run per captured half (config is in hand); the reap is
    // refcount-safe, so a credential still used elsewhere is kept and a
    // double-touch of the shared one is a harmless no-op.
    for h in &halves {
        reap_unreferenced_credentials_for_integration(ctx.pool, h).await;
    }

    for h in &halves {
        events::emit(
            ctx.events,
            SystemEvent::IntegrationDeleted {
                id: h.id.clone(),
                agent_id: ctx.agent_id.to_string(),
                kind: h.kind.clone(),
                by: IntegrationActor::Agent(ctx.agent_id.to_string()),
            },
        );
    }

    let removed: Vec<Value> = halves
        .iter()
        .map(|h| json!({ "id": h.id, "kind": h.kind, "title": h.title }))
        .collect();
    ToolResult::Success(json!({
        "status": "uninstalled",
        "name_prefix": name_prefix,
        "removed": removed,
    }))
}
