//! `list_watchers` agent tool.
//!
//! Lists watchers visible to the caller (created or attached); used to pick
//! the right `integration_id` for updates, or audit what will wake the agent.

use super::{ToolContext, ToolResult};
use crate::api::integrations::WatcherConfig;
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("list_watchers")
        .with_description(
            "List watcher integrations visible to you — both watchers you created and \
             watchers where you are the target. Use before update_watcher / delete_watcher \
             to find the right integration_id, or to audit what polling triggers will \
             wake you. \
             Diagnostics: attached_agents (id/name/status), has_live_target, \
             last_poll_outcome (including skipped_no_target/skipped_no_workspace), \
             last_poll_output, last_poll_duration_ms, and last_errors. \
             Skips are readiness checks, not external polls; last_polled_at tracks actual polls. \
             A watcher's `mode` is `realtime` (chat socket), `shell` (runs `poll_command`) or `http_poll` (Saturn \
             fetches in-process; an empty `poll_command` is then by design, not a fault). \
             Read-only.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "creator_only": {
                    "type": "boolean",
                    "description": "If true, return only watchers you created. Default false (also includes watchers others created that target you)."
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

    let watchers =
        match db::list_integrations_of_kind_visible_to_agent(ctx.pool, "watcher", ctx.agent_id)
            .await
        {
            Ok(w) => w,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

    let mut out = Vec::with_capacity(watchers.len());
    for w in watchers {
        let is_creator = w.created_by_kind == "agent" && w.created_by_id == ctx.agent_id;
        if creator_only && !is_creator {
            continue;
        }

        let agents = match db::get_agents_for_integration(ctx.pool, &w.id).await {
            Ok(agents) => agents,
            Err(e) => return ToolResult::Error(format!("DB error: {e}")),
        };
        let attached_agents: Vec<_> = agents
            .iter()
            .map(|agent| {
                json!({
                    "id": agent.id, "name": agent.title, "status": agent.status,
                })
            })
            .collect();
        let has_live_target = agents
            .iter()
            .any(|agent| agent.status != db::AgentStatus::Terminated);

        // On parse failure, still surface a placeholder row so delete_watcher works.
        let cfg: WatcherConfig = match serde_json::from_value(w.config.clone()) {
            Ok(c) => c,
            Err(e) => {
                out.push(json!({
                    "integration_id": w.id,
                    "name": w.title,
                    "is_creator": is_creator,
                    "attached_agents": attached_agents,
                    "has_live_target": has_live_target,
                    "error": format!("config parse failed: {}", e),
                }));
                continue;
            }
        };

        let mut summary = watcher_summary(
            &w.id,
            &w.title,
            w.next_fire_at,
            w.last_fire_at,
            &cfg,
            is_creator,
        );
        if super::mcp_catalog::Chat::installed(&w.config).is_some() {
            if is_creator && w.config["common_install"]["slug"] == "discord" {
                if let Ok(policy) =
                    super::mcp_catalog::discord_policy::Policy::parse(&w.config["common_install"])
                {
                    summary["discord"] = json!(policy);
                }
            }
            if is_creator && w.config["common_install"]["slug"] == "slack" {
                let r = &w.config["slack_routes"];
                summary["slack"] = json!({"paired":r["owner"].is_string(),"owner":r["owner"],"team":r["team"],"allowed_user_ids":w.config["common_install"]["allowed_user_ids"]});
            }
            summary["mode"] = json!("realtime");
            if db::watcher_has_unaccepted_credentials(ctx.pool, &w.id)
                .await
                .unwrap_or(true)
            {
                summary["status"] = json!("pending_credentials");
            }
            if is_creator
                && matches!(
                    w.config["common_install"]["discord_mode"].as_str(),
                    Some("dm" | "both")
                )
            {
                let owner = w.config["common_install"]["user_id"]
                    .as_str()
                    .unwrap_or_default();
                summary["owner_dm"] =
                    json!(if w.config["discord_routes"]["dm"][owner].is_string() {
                        "paired"
                    } else {
                        "not paired: send one DM when connected"
                    });
            }
            summary.as_object_mut().unwrap().remove("http_poll");
        }
        summary["attached_agents"] = json!(attached_agents);
        summary["has_live_target"] = json!(has_live_target);
        out.push(summary);
    }

    let count = out.len();
    ToolResult::Success(json!({ "watchers": out, "count": count }))
}

/// Per-watcher JSON.
/// http_poll watchers have empty `poll_command` by design (mode is
/// `"http_poll"` instead); shown request keeps `{{$credential}}`, never resolved.
fn watcher_summary(
    id: &str,
    name: &str,
    next_fire_at: Option<i64>,
    last_fire_at: Option<i64>,
    cfg: &WatcherConfig,
    is_creator: bool,
) -> Value {
    // Mirrors derive_status for kind=watcher (terminal-state-wins ordering).
    let status = if !cfg.enabled {
        "disabled"
    } else if cfg.consecutive_errors > 0 {
        "errors"
    } else if cfg.last_polled_at.is_none() {
        "idle"
    } else {
        "enabled"
    };

    let mut entry = json!({
        "integration_id": id,
        "name": name,
        "description": cfg.description,
        "interval_seconds": cfg.interval_seconds,
        "timeout_seconds": cfg.timeout_seconds,
        "on_fire_message": cfg.on_fire_message,
        "enabled": cfg.enabled,
        "persistent": cfg.persistent,
        "priority": cfg.priority,
        "status": status,
        "next_fire_at": next_fire_at,
        "last_fire_at": last_fire_at,
        "last_polled_at": cfg.last_polled_at,
        "consecutive_errors": cfg.consecutive_errors,
        // A missing version is a legacy raw ring: no exact-value scrub can
        // prove it safe, so hide it immediately until the next normal rewrite
        // purges it. Current-version diagnostics remain useful.
        "last_errors": if cfg.last_errors_version >= 1 { cfg.last_errors.clone() } else { Vec::new() },
        "last_poll_outcome": cfg.last_poll_outcome,
        "last_poll_output": cfg.last_poll_output,
        "last_poll_duration_ms": cfg.last_poll_duration_ms,
        "is_creator": is_creator,
    });
    let obj = entry.as_object_mut().expect("json object literal");
    match &cfg.http_poll {
        Some(hp) => {
            obj.insert("mode".into(), json!("http_poll"));
            obj.insert(
                "http_poll".into(),
                json!({
                    "request": format!("{} {}", hp.request.method, hp.request.url),
                    "cursor": hp.cursor,
                    "has_ack": hp.ack_request.is_some(),
                }),
            );
        }
        None => {
            obj.insert("mode".into(), json!("shell"));
            obj.insert("poll_command".into(), json!(cfg.poll_command));
        }
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::integrations::{HttpPollConfig, WatcherRequest};

    fn base_cfg() -> WatcherConfig {
        WatcherConfig {
            poll_command: String::new(),
            interval_seconds: 0,
            on_fire_message: "fired".into(),
            timeout_seconds: 35,
            description: None,
            persistent: false,
            priority: false,
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            last_errors_version: 1,
            credential_refs: vec![],
            last_poll_outcome: None,
            last_poll_output: None,
            last_poll_duration_ms: None,
            http_poll: None,
        }
    }

    #[test]
    fn legacy_raw_error_ring_is_hidden_until_rewritten() {
        let mut cfg = base_cfg();
        cfg.last_errors_version = 0;
        cfg.last_errors = vec!["historic-secret-never-public".into()];
        let shown = watcher_summary("id", "watcher", None, None, &cfg, true);
        assert_eq!(shown["last_errors"], serde_json::json!([]));
        assert!(!shown.to_string().contains("historic-secret-never-public"));

        cfg.last_errors_version = 1;
        let rewritten = watcher_summary("id", "watcher", None, None, &cfg, true);
        assert_eq!(
            rewritten["last_errors"],
            serde_json::json!(["historic-secret-never-public"])
        );
    }

    #[test]
    fn shell_watcher_reports_shell_mode_and_poll_command() {
        let mut cfg = base_cfg();
        cfg.poll_command = "curl https://example.com".into();
        let v = watcher_summary("id1", "w", None, None, &cfg, true);
        assert_eq!(v["mode"], "shell");
        assert_eq!(v["poll_command"], "curl https://example.com");
        assert!(
            v.get("http_poll").is_none(),
            "shell watcher must not carry an http_poll summary"
        );
    }

    #[test]
    fn http_poll_watcher_reports_mode_and_request_not_empty_poll_command() {
        let mut cfg = base_cfg();
        cfg.http_poll = Some(Box::new(HttpPollConfig {
            request: WatcherRequest {
                url: "https://api.telegram.org/bot{{$credential}}/getUpdates?offset={{cursor}}"
                    .into(),
                method: "GET".into(),
                headers: std::collections::HashMap::new(),
                body: None,
            },
            post_process: "cat".into(),
            ack_request: Some(WatcherRequest {
                url: "https://api.telegram.org/bot{{$credential}}/setMessageReaction".into(),
                method: "POST".into(),
                headers: std::collections::HashMap::new(),
                body: None,
            }),
            cursor: Some("42".into()),
        }));
        let v = watcher_summary("id2", "tg", None, None, &cfg, true);

        assert_eq!(v["mode"], "http_poll");
        assert!(
            v.get("poll_command").is_none(),
            "http_poll watcher must not surface a (misleading) empty poll_command"
        );
        let hp = &v["http_poll"];
        assert_eq!(
            hp["request"],
            "GET https://api.telegram.org/bot{{$credential}}/getUpdates?offset={{cursor}}"
        );
        assert_eq!(hp["cursor"], "42");
        assert_eq!(hp["has_ack"], true);
        // The request shows the placeholder, never a resolved secret.
        assert!(hp["request"].as_str().unwrap().contains("{{$credential}}"));
    }
}
