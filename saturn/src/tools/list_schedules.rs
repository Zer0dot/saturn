//! `list_schedules` agent tool.
//!
//! Returns the schedule integrations visible to the caller: ones the caller
//! created plus ones the caller is currently the target of (attached via
//! `agent_integrations`). Useful for the agent to audit what cron triggers
//! are about to wake them, or to pick the right `integration_id` for
//! `update_schedule` / `delete_schedule`.

use super::{ToolContext, ToolResult};
use crate::db;
use crate::scheduler::ScheduleView;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("list_schedules")
        .with_description(
            "List schedule integrations visible to you — both schedules you created and \
             schedules where you are the target (attached as a recipient). Use this before \
             calling update_schedule / delete_schedule to find the right integration_id, \
             or to audit what cron triggers will wake you. Read-only.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "creator_only": {
                    "type": "boolean",
                    "description": "If true, return only schedules you created. Default false (also includes schedules others created that target you)."
                }
            },
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let creator_only = args
        .get("creator_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let schedules =
        match db::list_integrations_of_kind_visible_to_agent(ctx.pool, "schedule", ctx.agent_id)
            .await
        {
            Ok(s) => s,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

    // Resolve target agent IDs (every agent currently attached) in one
    // batched query rather than one per schedule.
    let ids: Vec<String> = schedules.iter().map(|s| s.id.clone()).collect();
    let mut agents_by_integration = db::list_agents_for_integrations(ctx.pool, &ids)
        .await
        .unwrap_or_default();

    let mut out = Vec::with_capacity(schedules.len());
    for s in &schedules {
        let is_creator = s.created_by_kind == "agent" && s.created_by_id == ctx.agent_id;
        if creator_only && !is_creator {
            continue;
        }

        let target_agent_ids = agents_by_integration.remove(&s.id).unwrap_or_default();

        let view = ScheduleView::from_config(&s.config).unwrap_or_else(|_| ScheduleView {
            oneshot: false,
            cron: None,
            fire_at: None,
            message: String::new(),
            enabled: true,
            ephemeral: true,
        });
        let mut entry = json!({
            "integration_id": s.id,
            "name": s.title,
            "oneshot": view.oneshot,
            "message": view.message,
            "target_agent_ids": target_agent_ids,
            "next_fire_at": s.next_fire_at,
            "last_fire_at": s.last_fire_at,
            "ephemeral": view.ephemeral,
            "is_creator": is_creator,
        });
        if view.oneshot {
            // For one-shot, surface fire_at (mirrors the create_schedule arg)
            // so the agent can correlate with what they (or another agent) set.
            if let Some(fire_at) = view.fire_at {
                entry["fire_at"] = json!(fire_at);
            }
        } else {
            entry["cron"] = json!(view.cron.as_deref().unwrap_or(""));
            entry["enabled"] = json!(view.enabled);
        }
        out.push(entry);
    }

    ToolResult::Success(json!({ "schedules": out, "count": out.len() }))
}
