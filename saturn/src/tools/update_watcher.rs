//! `update_watcher` agent tool.
//!
//! Mutates a watcher's editable fields; runtime-owned read-only state
//! (`last_polled_at`, `consecutive_errors`, `last_errors`, `last_fire_at`)
//! is not exposed for edit. Auth: caller must be creator or attached target.

use super::create_watcher::MAX_TIMEOUT_SECONDS;
use super::integration_auth::require_integration_owner_or_attached;
use super::integration_update::{apply_fields, emit_updated, fetch};
use super::mcp_catalog::discord_policy::{Mode, Policy};
use super::{Args, ToolContext, ToolError, ToolResult};
use crate::api::integrations::WatcherConfig;
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

/// Discord and Slack access fields; edits to them need owner approval.
const ACCESS_FIELDS: [&str; 4] = [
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
    run(ctx, args)
        .await
        .unwrap_or_else(|ToolError(message)| ToolResult::Error(message))
}

async fn run(ctx: &ToolContext<'_>, args: &Value) -> Result<ToolResult, ToolError> {
    let integration_id = args.nonempty_str("integration_id")?;
    let priority = args.get("priority");
    if priority.is_some_and(|priority| !priority.is_boolean()) {
        return Err("'priority' must be a boolean".into());
    }
    let name = args.opt_str("name");
    let timeout = args.opt_i64("timeout_seconds");
    let enabled = args.opt_bool("enabled");
    let persistent = args.opt_bool("persistent");
    let text = |key| args.opt_str(key).map(Value::from);
    let description = text("description").map(|d| if d == "" { Value::Null } else { d });
    let interval = args.opt_i64("interval_seconds").map(|i| i as u32);
    let fields = [
        ("priority", priority.cloned()),
        ("description", description),
        ("poll_command", text("poll_command")),
        ("interval_seconds", interval.map(Value::from)),
        ("on_fire_message", text("on_fire_message")),
        ("timeout_seconds", timeout.map(Value::from)),
        ("persistent", persistent.map(Value::from)),
        ("enabled", enabled.map(Value::from)),
    ];
    let access_edit = ACCESS_FIELDS.iter().any(|key| args.get(*key).is_some());
    if !access_edit && name.is_none() && fields.iter().all(|(_, value)| value.is_none()) {
        return Err("Nothing to update: pass at least one editable field".into());
    }
    // A provided empty string is an error, not a way to leave a field as-is.
    for key in ["name", "poll_command", "on_fire_message"] {
        if args.opt_str(key) == Some("") {
            return Err(format!("'{key}' must not be empty if provided").into());
        }
    }
    if let Some(t) = timeout {
        if !(1..=MAX_TIMEOUT_SECONDS as i64).contains(&t) {
            return Err(format!(
                "timeout_seconds must be in [1, {}]; got {}",
                MAX_TIMEOUT_SECONDS, t
            )
            .into());
        }
    }

    let integration = fetch(ctx, integration_id, "watcher", "Watcher").await?;
    require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await?;
    serde_json::from_value::<WatcherConfig>(integration.config.clone())
        .map_err(|e| format!("Existing watcher config failed to parse: {}", e))?;
    if access_edit {
        return request_access_change(ctx, &integration, args).await;
    }
    let chat = super::mcp_catalog::Chat::installed(&integration.config).is_some();
    if persistent == Some(false) && chat {
        return Err("Discord and Slack require persistent delivery to prevent replay".into());
    }
    let mut patch = serde_json::Map::new();
    let mut fields_changed = apply_fields(&mut patch, fields);

    // `name` maps to the integration's `title`; must stay unique per agent.
    let new_title = name.filter(|n| *n != integration.title);
    if let Some(n) = new_title {
        let existing = db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
            .await
            .map_err(|e| format!("DB error checking name collision: {}", e))?;
        if existing
            .iter()
            .any(|e| e.kind == "watcher" && e.id != integration.id && e.title == n)
        {
            return Err(format!(
                "You already have a watcher named '{}'. Names must be unique per agent.",
                n
            )
            .into());
        }
        fields_changed.push("name".into());
    }

    let update = db::patch_watcher_metadata(ctx.pool, integration_id, new_title, &patch)
        .await
        .map_err(|e| format!("Failed to update watcher: {}", e))?
        .ok_or_else(|| format!("Watcher '{}' not found", integration_id))?;
    if chat && enabled == Some(false) {
        ctx.watcher_runtime.cancel(integration_id);
    }
    if update.errors_reset {
        fields_changed.push("consecutive_errors".into());
    }

    emit_updated(ctx, &integration, &fields_changed).await;
    Ok(ToolResult::Success(json!({
        "status": "updated",
        "integration_id": integration_id,
        "fields_changed": fields_changed,
        "next_fire_at_reseeded": update.reseeded_next_fire_at,
    })))
}

fn discord_policy_patch(prior: &Value, args: &Value) -> Result<Policy, String> {
    let current = Policy::parse(prior)?;
    let mut next = json!(current);
    for (key, value) in args.as_object().ok_or("Expected watcher update fields")? {
        if ACCESS_FIELDS.contains(&key.as_str()) {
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
) -> Result<ToolResult, ToolError> {
    let prior = &watcher.config["common_install"];
    if watcher.created_by_kind != "agent" || watcher.created_by_id != ctx.agent_id {
        return Err("Only the watcher creator can request access changes.".into());
    }
    let (mut proposed, summary) = match prior["slug"].as_str() {
        Some("discord") => {
            let policy = discord_policy_patch(prior, args)?;
            let summary = format!(
                "Replace Discord access for agent {} (watcher {})? {} Previous routes reset; send a new message after reconnect.",
                ctx.agent_id, watcher.id, policy.summary()
            );
            (json!(policy), summary)
        }
        Some("slack") => super::discord_approval::slack_patch(watcher, args)?,
        _ => return Err("Access settings require a Discord or Slack watcher.".into()),
    };
    let attached = db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await?;
    let prefix = prior["prefix"]
        .as_str()
        .ok_or("Missing chat install prefix.")?;
    let rows = super::uninstall_common_integration::installed_rows(&attached, prefix, ctx.agent_id);
    let sender = rows
        .iter()
        .find(|row| row.kind == "http")
        .ok_or("Missing chat sender.")?;
    if rows.len() != 2 || !rows.iter().any(|row| row.id == watcher.id) {
        return Err("Expected one matching chat install.".into());
    }
    proposed["slug"] = prior["slug"].clone();
    proposed["prefix"] = json!(prefix);
    proposed["revision"] = json!(uuid::Uuid::new_v4().to_string());
    Ok(super::discord_approval::request(ctx, watcher, sender, proposed, summary).await)
}
