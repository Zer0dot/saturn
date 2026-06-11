//! `list_common_integrations` agent tool.
//!
//! Returns the curated catalog of pre-vetted MCP-integration setups
//! (with their paired watcher where applicable). Agent calls this first
//! and uses the slug from a matching entry to call
//! `install_common_integration` — eliminating the "guess the npm
//! package name" failure mode that hits manual `create_mcp_integration`.

use super::mcp_catalog::{catalog, WatcherCredentialStrategy};
use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("list_common_integrations")
        .with_description(
            "List pre-vetted integrations Saturn can one-shot for you (Telegram, Slack, etc.). \
             Each entry includes the slug to pass to `install_common_integration`, what the \
             integration does (MCP-only / watcher-only / both halves), env credentials needed, \
             and verified-at date. \
             \
             **Always try this BEFORE `create_mcp_integration` manually.** Catalog packages \
             are verified; manual setup is a fallback. Read-only.",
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
                    "description": "Optional substring filter — case-insensitive match against slug, name, or description."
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
        .map(|s| s.to_lowercase());

    let mut out = Vec::new();
    for entry in catalog() {
        if let Some(t) = tag_filter.as_deref() {
            if !entry.tags.iter().any(|tag| tag.to_lowercase() == t) {
                continue;
            }
        }
        if let Some(s) = search_filter.as_deref() {
            let haystack =
                format!("{} {} {}", entry.slug, entry.name, entry.description).to_lowercase();
            if !haystack.contains(s) {
                continue;
            }
        }

        // Surface the env-var names ONLY (never values) so the agent
        // knows what the user will be asked for.
        let mut halves: Vec<&'static str> = Vec::new();
        let mut env_vars: Vec<String> = Vec::new();
        if let Some(mcp) = entry.mcp.as_ref() {
            halves.push("mcp");
            for c in &mcp.env_credentials {
                env_vars.push(c.name.clone());
            }
        }
        if let Some(watcher) = entry.watcher.as_ref() {
            halves.push("watcher");
            // For ReuseFromCompanionMcp the credentials come from the
            // companion MCP — no new prompts. For Collect the watcher
            // would prompt independently.
            if let WatcherCredentialStrategy::Collect { specs } = &watcher.credential_strategy {
                for c in specs {
                    env_vars.push(c.name.clone());
                }
            }
        }

        out.push(json!({
            "slug": entry.slug,
            "name": entry.name,
            "description": entry.description,
            "tags": entry.tags,
            "verified_at": entry.verified_at,
            "halves": halves,
            "env_vars_required": env_vars,
        }));
    }

    let count = out.len();
    ToolResult::Success(json!({ "integrations": out, "count": count }))
}
