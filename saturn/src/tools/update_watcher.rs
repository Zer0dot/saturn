//! `update_watcher` agent tool.
//!
//! Mutates a watcher's editable fields; runtime-owned read-only state
//! (`last_polled_at`, `consecutive_errors`, `last_errors`, `last_fire_at`)
//! is not exposed for edit. Auth: caller must be creator or attached target.

use super::create_watcher::MAX_TIMEOUT_SECONDS;
use super::mcp_catalog::discord_policy::{Mode, Policy};
use super::{ToolContext, ToolResult};
use crate::api::integrations::WatcherConfig;
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::{
    integration_target_for_event, parse_integration_id_arg, require_integration_owner_or_attached,
    require_kind,
};
use genai::chat::Tool;
use serde_json::{json, Value};

const DISCORD_FIELDS: [&str; 4] = [
    "discord_mode",
    "channel_id",
    "allowed_user_ids",
    "allow_all",
];

pub fn tool() -> Tool {
    Tool::new("update_watcher")
        .with_description(
            "Patch a created or attached watcher. Re-enabling resets errors. For shared-agent sender edits use list_watchers first; submit separately and await token owner approval."
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "From list_watchers."
                },
                "discord_mode": {"type":"string", "enum":["private","dm","shared","both"], "description":"Discord inputs. dm removes the channel."},
                "channel_id": {"type":"string", "description":"Discord channel."},
                "allowed_user_ids": {"type":"array", "maxItems":8, "items":{"type":"string"}, "description":"Replace extra Slack or Discord IDs. [] restores owner only."},
                "allow_all": {"type":"boolean", "description":"Explicitly open ALL enabled Discord inputs."},
                "name": { "type": "string" },
                "description": { "type": "string" },
                "poll_command": { "type": "string" },
                "interval_seconds": { "type": "integer", "minimum": 0 },
                "on_fire_message": { "type": "string" },
                "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 600 },
                "enabled": { "type": "boolean" },
                "priority": { "type": "boolean", "description": "Default false. Interrupts the recipient; requires persistent: true." },
                "persistent": { "type": "boolean", "description": "false: fires spawn an ephemeral fork. true: fires land in the inbox." }
            },
            "required": ["integration_id"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let integration_id = match parse_integration_id_arg(args) {
        Ok(id) => id,
        Err(e) => return e,
    };

    // Option distinguishes "not provided" from "provided as empty string" (error).
    let new_name = args.get("name").and_then(|v| v.as_str());
    let new_description = args.get("description").and_then(|v| v.as_str());
    let new_poll_command = args.get("poll_command").and_then(|v| v.as_str());
    let new_interval = args
        .get("interval_seconds")
        .and_then(|v| v.as_i64())
        .map(|i| i as u32);
    let new_on_fire = args.get("on_fire_message").and_then(|v| v.as_str());
    let new_timeout = args.get("timeout_seconds").and_then(|v| v.as_i64());
    let new_enabled = args.get("enabled").and_then(|v| v.as_bool());
    let new_persistent = args.get("persistent").and_then(|v| v.as_bool());
    let new_priority = match args.get("priority") {
        None => None,
        Some(Value::Bool(priority)) => Some(*priority),
        _ => return ToolResult::Error("'priority' must be a boolean".into()),
    };

    let access_edit = DISCORD_FIELDS.iter().any(|key| args.get(*key).is_some());
    if !access_edit
        && new_name.is_none()
        && new_description.is_none()
        && new_poll_command.is_none()
        && new_interval.is_none()
        && new_on_fire.is_none()
        && new_timeout.is_none()
        && new_enabled.is_none()
        && new_persistent.is_none()
        && new_priority.is_none()
    {
        return ToolResult::Error("Nothing to update: pass at least one editable field".into());
    }

    // Validate only explicitly-provided fields; "not provided" means leave as-is.
    if matches!(new_name, Some("")) {
        return ToolResult::Error("'name' must not be empty if provided".into());
    }
    if matches!(new_poll_command, Some("")) {
        return ToolResult::Error("'poll_command' must not be empty if provided".into());
    }
    if matches!(new_on_fire, Some("")) {
        return ToolResult::Error("'on_fire_message' must not be empty if provided".into());
    }
    if let Some(t) = new_timeout {
        if !(1..=MAX_TIMEOUT_SECONDS as i64).contains(&t) {
            return ToolResult::Error(format!(
                "timeout_seconds must be in [1, {}]; got {}",
                MAX_TIMEOUT_SECONDS, t
            ));
        }
    }

    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => return ToolResult::Error(format!("Watcher '{}' not found", integration_id)),
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    if let Err(e) = require_kind(&integration, "watcher") {
        return e;
    }

    if let Err(msg) =
        require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await
    {
        return ToolResult::Error(msg);
    }

    if let Err(e) = serde_json::from_value::<WatcherConfig>(integration.config.clone()) {
        return ToolResult::Error(format!("Existing watcher config failed to parse: {}", e));
    }

    if access_edit {
        return request_access_change(ctx, &integration, args).await;
    }

    if new_persistent == Some(false)
        && super::mcp_catalog::Chat::installed(&integration.config).is_some()
    {
        return ToolResult::Error(
            "Discord and Slack require persistent delivery to prevent replay".into(),
        );
    }
    let mut patch = serde_json::Map::new();
    if let Some(priority) = new_priority {
        patch.insert("priority".into(), json!(priority));
    }
    let mut fields_changed: Vec<String> = Vec::new();
    if new_priority.is_some() {
        fields_changed.push("priority".into());
    }
    if let Some(d) = new_description {
        patch.insert(
            "description".into(),
            if d.is_empty() { Value::Null } else { json!(d) },
        );
        fields_changed.push("description".into());
    }
    if let Some(p) = new_poll_command {
        patch.insert("poll_command".into(), json!(p));
        fields_changed.push("poll_command".into());
    }
    if let Some(i) = new_interval {
        patch.insert("interval_seconds".into(), json!(i));
        fields_changed.push("interval_seconds".into());
    }
    if let Some(m) = new_on_fire {
        patch.insert("on_fire_message".into(), json!(m));
        fields_changed.push("on_fire_message".into());
    }
    if let Some(t) = new_timeout {
        patch.insert("timeout_seconds".into(), json!(t));
        fields_changed.push("timeout_seconds".into());
    }
    if let Some(p) = new_persistent {
        patch.insert("persistent".into(), json!(p));
        fields_changed.push("persistent".into());
    }
    if let Some(e) = new_enabled {
        patch.insert("enabled".into(), json!(e));
        fields_changed.push("enabled".into());
    }

    // `name` maps to the integration's `title`; must stay unique per agent.
    let mut new_title: Option<String> = None;
    if let Some(n) = new_name {
        if n != integration.title {
            match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
                Ok(existing) => {
                    for e in &existing {
                        if e.kind == "watcher" && e.id != integration.id && e.title == n {
                            return ToolResult::Error(format!(
                                "You already have a watcher named '{}'. Names must be unique \
                                 per agent.",
                                n
                            ));
                        }
                    }
                }
                Err(e) => {
                    return ToolResult::Error(format!("DB error checking name collision: {}", e))
                }
            }
            new_title = Some(n.to_string());
            fields_changed.push("name".into());
        }
    }

    let update =
        match db::patch_watcher_metadata(ctx.pool, integration_id, new_title.as_deref(), &patch)
            .await
        {
            Ok(Some(update)) => update,
            Ok(None) => {
                return ToolResult::Error(format!("Watcher '{}' not found", integration_id))
            }
            Err(e) => return ToolResult::Error(format!("Failed to update watcher: {}", e)),
        };
    if super::mcp_catalog::Chat::installed(&integration.config).is_some()
        && new_enabled == Some(false)
    {
        ctx.watcher_runtime.cancel(integration_id);
    }
    if update.errors_reset {
        fields_changed.push("consecutive_errors".into());
    }

    let target_agent_id = integration_target_for_event(ctx.pool, ctx.agent_id, &integration).await;
    events::emit(
        ctx.events,
        SystemEvent::IntegrationUpdated {
            id: integration_id.to_string(),
            agent_id: target_agent_id,
            kind: "watcher".to_string(),
            fields_changed: fields_changed.clone(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    ToolResult::Success(json!({
        "status": "updated",
        "integration_id": integration_id,
        "fields_changed": fields_changed,
        "next_fire_at_reseeded": update.reseeded_next_fire_at,
    }))
}

fn discord_policy_patch(prior: &Value, args: &Value) -> Result<Policy, String> {
    let current = Policy::parse(prior)?;
    let mut next = json!(current);
    for (key, value) in args.as_object().ok_or("Expected watcher update fields")? {
        if DISCORD_FIELDS.contains(&key.as_str()) {
            next[key] = value.clone();
        } else if key != "integration_id" {
            return Err(
                "Submit Discord access fields separately; the owner ID cannot change.".into(),
            );
        }
    }
    if args.get("allowed_user_ids").is_some() && args.get("allow_all").is_none() {
        next["allow_all"] = json!(false);
    }
    if next["discord_mode"] == "dm" && args.get("channel_id").is_none() {
        next["channel_id"] = Value::Null;
    }
    let next = Policy::parse(&next)?;
    let changed_sources =
        current.discord_mode != next.discord_mode || current.channel_id != next.channel_id;
    if changed_sources && next.allow_all && args.get("allow_all").is_none() {
        return Err("Set allow_all explicitly when changing sources open to everyone.".into());
    }
    if changed_sources && next.discord_mode == Mode::Private {
        return Err(
            "Cannot redirect full agent history to another private channel. Use a fresh agent."
                .into(),
        );
    }
    Ok(next)
}

async fn request_access_change(
    ctx: &ToolContext<'_>,
    watcher: &db::Integration,
    args: &Value,
) -> ToolResult {
    let prior = &watcher.config["common_install"];
    if watcher.created_by_kind != "agent" || watcher.created_by_id != ctx.agent_id {
        return ToolResult::Error("Only the watcher creator can request access changes.".into());
    }
    let (mut proposed, summary) = match prior["slug"].as_str() {
        Some("discord") => {
            let policy = match discord_policy_patch(prior, args) {
                Ok(policy) => policy,
                Err(e) => return ToolResult::Error(e),
            };
            let summary = format!(
                "Replace Discord access for agent {} (watcher {})? {} Previous routes reset; send a new message after reconnect.",
                ctx.agent_id, watcher.id, policy.summary()
            );
            (json!(policy), summary)
        }
        Some("slack") => match super::discord_approval::slack_patch(watcher, args) {
            Ok(change) => change,
            Err(e) => return ToolResult::Error(e),
        },
        _ => {
            return ToolResult::Error("Access settings require a Discord or Slack watcher.".into())
        }
    };
    let attached = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(rows) => rows,
        Err(e) => return ToolResult::Error(format!("DB error: {e}")),
    };
    let Some(prefix) = prior["prefix"].as_str() else {
        return ToolResult::Error("Missing chat install prefix.".into());
    };
    let rows = super::uninstall_common_integration::installed_rows(&attached, prefix, ctx.agent_id);
    let Some(sender) = rows.iter().find(|row| row.kind == "http") else {
        return ToolResult::Error("Missing chat sender.".into());
    };
    if rows.len() != 2 || !rows.iter().any(|row| row.id == watcher.id) {
        return ToolResult::Error("Expected one matching chat install.".into());
    }
    proposed["slug"] = prior["slug"].clone();
    proposed["prefix"] = json!(prefix);
    proposed["revision"] = json!(uuid::Uuid::new_v4().to_string());
    super::discord_approval::request(ctx, watcher, sender, proposed, summary).await
}
