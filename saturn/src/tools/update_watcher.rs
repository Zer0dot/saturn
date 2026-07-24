//! `update_watcher` agent tool.
//!
//! Mutates a watcher's editable fields; runtime-owned read-only state
//! (`last_polled_at`, `consecutive_errors`, `last_errors`, `last_fire_at`)
//! is not exposed for edit. Auth: caller must be creator or attached target.

use super::create_watcher::MAX_TIMEOUT_SECONDS;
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

pub fn tool() -> Tool {
    Tool::new("update_watcher")
        .with_description(
            "Update a watcher integration. Pass `integration_id` plus any subset of \
             `name`, `description`, `poll_command`, `interval_seconds`, `on_fire_message`, \
             `timeout_seconds`, `enabled`, `persistent`. Editing `poll_command` is allowed \
             (no delete-and-recreate dance for trivial fixes). `persistent` toggles apply \
             from the next fire. \
             \
             Re-enabling a previously disabled watcher (`enabled: true` after `false`) \
             reseeds `next_fire_at = now()` so the first poll runs on the next dispatcher \
             tick — agents don't have to wait through a stale interval. Auth: you must be \
             the creator OR currently attached.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "Watcher's integration ID (from list_watchers or create_watcher)."
                },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "poll_command": { "type": "string" },
                "interval_seconds": { "type": "integer", "minimum": 0 },
                "on_fire_message": { "type": "string" },
                "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 600 },
                "enabled": { "type": "boolean" },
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

    if new_name.is_none()
        && new_description.is_none()
        && new_poll_command.is_none()
        && new_interval.is_none()
        && new_on_fire.is_none()
        && new_timeout.is_none()
        && new_enabled.is_none()
        && new_persistent.is_none()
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

    // Detects "was disabled, now enabled" to trigger next_fire_at reseed.
    let mut cfg: WatcherConfig = match serde_json::from_value(integration.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            return ToolResult::Error(format!("Existing watcher config failed to parse: {}", e))
        }
    };
    let was_enabled = cfg.enabled;

    let mut fields_changed: Vec<String> = Vec::new();
    if let Some(d) = new_description {
        cfg.description = if d.is_empty() {
            None
        } else {
            Some(d.to_string())
        };
        fields_changed.push("description".into());
    }
    if let Some(p) = new_poll_command {
        cfg.poll_command = p.to_string();
        fields_changed.push("poll_command".into());
    }
    if let Some(i) = new_interval {
        cfg.interval_seconds = i;
        fields_changed.push("interval_seconds".into());
    }
    if let Some(m) = new_on_fire {
        cfg.on_fire_message = m.to_string();
        fields_changed.push("on_fire_message".into());
    }
    if let Some(t) = new_timeout {
        cfg.timeout_seconds = t as u32;
        fields_changed.push("timeout_seconds".into());
    }
    if let Some(p) = new_persistent {
        cfg.persistent = p;
        fields_changed.push("persistent".into());
    }
    if let Some(e) = new_enabled {
        cfg.enabled = e;
        fields_changed.push("enabled".into());
        // Re-enable clears consecutive_errors; last_errors kept as audit trail.
        if e && !was_enabled && cfg.consecutive_errors > 0 {
            cfg.consecutive_errors = 0;
            fields_changed.push("consecutive_errors".into());
        }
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

    let config_str = match serde_json::to_string(&cfg) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    if let Err(e) = db::update_integration(
        ctx.pool,
        integration_id,
        new_title.as_deref(),
        Some(&config_str),
        None,
    )
    .await
    {
        return ToolResult::Error(format!("Failed to update watcher: {}", e));
    }

    // Reseed next_fire_at on re-enable — the old value may be stale.
    let mut reseeded_next_fire_at: Option<i64> = None;
    if let Some(true) = new_enabled {
        if !was_enabled {
            let now_secs = chrono::Utc::now().timestamp();
            if let Err(e) =
                db::set_integration_next_fire_at(ctx.pool, integration_id, now_secs).await
            {
                return ToolResult::Error(format!(
                    "Config updated but failed to reseed next_fire_at on re-enable: {}",
                    e
                ));
            }
            reseeded_next_fire_at = Some(now_secs);
        }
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
        "next_fire_at_reseeded": reseeded_next_fire_at,
    }))
}
