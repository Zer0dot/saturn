//! `list_schedules` agent tool.
//!
//! Lists schedules visible to the caller (created or targeted); used to audit
//! upcoming cron triggers or pick the right `integration_id` for updates.

use super::{integration_auth::visible_integrations, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let schedules = visible_integrations(ctx, "schedule", args).await?;
    let ids: Vec<String> = schedules.iter().map(|(s, _)| s.id.clone()).collect();
    let mut agents_by_integration = db::list_agents_for_integrations(ctx.pool, &ids)
        .await
        .unwrap_or_default();
    let out: Vec<Value> = schedules
        .iter()
        .map(|(s, is_creator)| {
            let target_agent_ids = agents_by_integration.remove(&s.id).unwrap_or_default();
            schedule_summary(s, target_agent_ids, *is_creator)
        })
        .collect();
    Ok(json!({ "schedules": out, "count": out.len() }))
}

/// Per-schedule JSON. A config parse failure yields an explicit error row,
/// never a fabricated enabled schedule that would hide the corruption.
fn schedule_summary(s: &db::Integration, target_agent_ids: Vec<String>, is_creator: bool) -> Value {
    let view = match ScheduleView::from_config(&s.config) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "integration_id": s.id,
                "name": s.title,
                "target_agent_ids": target_agent_ids,
                "is_creator": is_creator,
                "error": format!("config parse failed: {}", e),
            });
        }
    };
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
        // Mirrors the create_schedule fire_at arg for correlation.
        if let Some(fire_at) = view.fire_at {
            entry["fire_at"] = json!(fire_at);
        }
    } else {
        entry["cron"] = json!(view.cron.as_deref().unwrap_or(""));
        entry["enabled"] = json!(view.enabled);
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Integration;

    fn integration_with_config(config: Value) -> Integration {
        Integration {
            id: "sched-1".into(),
            kind: "schedule".into(),
            node_type: "schedule".into(),
            title: "morning".into(),
            config,
            discoverable: true,
            scope: "self_only".into(),
            created_by_kind: "agent".into(),
            created_by_id: "alice".into(),
            credential_id: None,
            next_fire_at: None,
            last_fire_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn corrupt_config_surfaces_error_row_not_default_enabled() {
        // Config missing the required `message` field → parse error.
        let s = integration_with_config(json!({ "cron": "0 * * * * *" }));
        let v = schedule_summary(&s, vec![], true);
        assert_eq!(v["integration_id"], "sched-1");
        assert!(
            v.get("error").is_some(),
            "corrupt row must carry an error string"
        );
        assert!(
            v.get("enabled").is_none(),
            "corrupt row must not masquerade as an enabled schedule"
        );
        assert!(
            v.get("cron").is_none(),
            "corrupt row must not fabricate schedule fields"
        );
    }

    #[test]
    fn valid_config_reports_cron_and_enabled() {
        let s = integration_with_config(json!({
            "cron": "0 0 9 * * *",
            "message": "morning",
            "enabled": true,
        }));
        let v = schedule_summary(&s, vec!["bob".into()], false);
        assert!(v.get("error").is_none());
        assert_eq!(v["cron"], "0 0 9 * * *");
        assert_eq!(v["enabled"], true);
        assert_eq!(v["oneshot"], false);
        assert_eq!(v["target_agent_ids"][0], "bob");
    }
}
