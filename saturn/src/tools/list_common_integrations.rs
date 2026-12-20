//! `list_common_integrations` agent tool.
//!
//! Returns the curated integration catalog; the agent picks a slug to
//! pass to `install_common_integration`, avoiding manual-setup guesswork.

use super::mcp_catalog::{catalog, WatcherCredentialStrategy};
use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("list_common_integrations")
        .with_description(
            "For setup, search by service (e.g. Slack) and walk through the matching setup one step at a time before asking for IDs. \
             Try this BEFORE manual setup; pass the slug to install_common_integration.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "tag": {
                    "type": "string",
                    "description": "Optional filter — return only entries with this tag (e.g. 'chat', 'dev')."
                },
                "search": {
                    "type": "string",
                    "description": "Service or setup request, e.g. set up Slack. Single matches include setup guidance."
                }
            },
            "additionalProperties": false
        }))
}

pub async fn exec(_ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let tag_filter = args
        .get("tag")
        .and_then(|v| v.as_str())
        .map(|s| s.to_lowercase());
    let search_filter = args
        .get("search")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_end_matches(['!', '.', '?']).to_lowercase());
    let query = search_filter.as_deref().map(|s| {
        ["set up ", "setup ", "install ", "connect "]
            .iter()
            .find_map(|prefix| s.strip_prefix(prefix))
            .unwrap_or(s)
            .trim()
    });

    let mut out = Vec::new();
    let entries = catalog();
    let mut selected = None;
    for entry in &entries {
        if let Some(t) = tag_filter.as_deref() {
            if !entry.tags.iter().any(|tag| tag.to_lowercase() == t) {
                continue;
            }
        }
        if let Some(s) = query {
            let haystack =
                format!("{} {} {}", entry.slug, entry.name, entry.description).to_lowercase();
            if !haystack.contains(s) {
                continue;
            }
        }

        // Env-var names only — never values — so the agent knows what to ask for.
        let mut halves: Vec<&'static str> = Vec::new();
        let mut env_vars: Vec<String> = Vec::new();
        if entry.http_integration.is_some() {
            halves.push("http");
        }
        if entry.remote_mcp.is_some() {
            halves.push("mcp");
        }
        if let Some(watcher) = entry.watcher.as_ref() {
            halves.push("watcher");
            let WatcherCredentialStrategy::Collect { specs } = &watcher.credential_strategy;
            for c in specs {
                env_vars.push(c.name.clone());
            }
        }

        selected = Some(entry);
        out.push(json!({
            "slug": entry.slug,
            "name": entry.name,
            "description": entry.description,
            "tags": entry.tags,
            "verified_at": (!entry.verified_at.is_empty()).then_some(&entry.verified_at),
            "oauth": entry.remote_mcp.is_some(),
            "halves": halves,
            "env_vars_required": env_vars,
        }));
    }
    let count = out.len();
    if count == 1 && query.is_some_and(|q| !q.is_empty()) {
        if let Some(setup) = selected.and_then(super::mcp_catalog::setup::guide) {
            out[0]["setup"] = setup;
        }
    }
    ToolResult::Success(json!({ "integrations": out, "count": count }))
}
