//! Private human-authenticated app previews, with no public sharing toggle.
//! Supervised publication never accepts a destination URL or port.
use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn tool() -> Tool {
    Tool::new("publish_app")
        .with_description(
            "Show a running app to humans in a private preview you cannot see; verify it yourself first. Local self-host browser: own origin (modules, cookies, storage); external scripts only from cdnjs.cloudflare.com, cdn.jsdelivr.net/npm, unpkg.com, cdn.tailwindcss.com, code.jquery.com. Otherwise: opaque frame, relative assets/fetch/SSE/WS only.",
        )
        .with_schema(json!({
            "type": "object", "additionalProperties": false,
            "properties": {
                "command": {"type": "string", "description": "Launch managed-worker app on broker-selected 127.0.0.1:$PORT; no existing URL. Stops with agent."},
                "working_dir": {"type": "string", "description": "Optional workspace-relative directory."}
            },
            "required": ["command"]
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    command: String,
    working_dir: Option<String>,
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let input: Input = match serde_json::from_value(args.clone()) {
        Ok(input) => input,
        Err(_) => {
            return ToolResult::Error(
                "publish_app accepts only command and optional working_dir".into(),
            )
        }
    };
    if input.command.trim().is_empty() || input.command.len() > 16 * 1024 {
        return ToolResult::Error("App command must be nonempty and at most 16 KiB".into());
    }
    let epoch = ctx.demos.publication_epoch(ctx.agent_id);
    if let Err(error) = require_live_agent(ctx.pool, ctx.agent_id).await {
        return ToolResult::Error(error);
    }
    let working_dir: Option<PathBuf> = input
        .working_dir
        .as_deref()
        .map(|path| {
            super::read_file::resolve_path_from(
                path,
                ctx.workspace_dir,
                ctx.config.bash.working_dir.as_deref(),
            )
        })
        .or_else(|| ctx.workspace_dir.map(std::path::Path::to_path_buf))
        .or_else(|| ctx.config.bash.working_dir.as_ref().map(PathBuf::from));
    if let Some(path) = &working_dir {
        if let Err(error) =
            super::protected::validate_agent_tool_path(ctx, path, "used as app directory").await
        {
            return ToolResult::Error(error);
        }
    }
    match ctx
        .demos
        .publish(
            ctx.agent_id,
            &ctx.config.bash,
            &input.command,
            working_dir.as_deref(),
            ctx.sandbox,
        )
        .await
    {
        Ok(id) => {
            if let Err(error) =
                finish_publication(ctx.pool, &ctx.demos, ctx.agent_id, &id, epoch).await
            {
                return ToolResult::Error(error);
            }
            ToolResult::Success(json!({
                "id": id,
                "viewer_path": format!("{}/demos/{id}/view", ctx.api.api_base()),
                "markdown": format!("[Open app preview]({}/demos/{id}/view)", ctx.api.api_base()),
                "limitations": limitations(ctx.demos.private_origins()),
            }))
        }
        Err(error) => ToolResult::Error(format!("App publication failed: {error}")),
    }
}

fn limitations(private_origin: bool) -> &'static str {
    if private_origin {
        "Private human-authenticated preview; no public sharing toggle. Opened from a browser on the Saturn machine it gets its own origin: same-app HTTP/SSE/WS, ES modules, cookies and storage work; external scripts/styles only from cdnjs.cloudflare.com, cdn.jsdelivr.net/npm, unpkg.com, cdn.tailwindcss.com, code.jquery.com and Google Fonts; connections only to the app itself. Remote browsers get a sandboxed frame without modules, cookies or storage. Shared agent network domain, not strong per-agent listener isolation."
    } else {
        "Private human-authenticated preview only; no public sharing toggle. App-relative HTTP/SSE/WS and in-frame fragment links only; no cookies/storage/SW/document navigation. Shared agent network domain, not strong per-agent listener isolation."
    }
}

pub(crate) async fn require_live_agent(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
) -> Result<(), String> {
    match crate::db::get_agent(pool, agent_id).await {
        Ok(Some(agent)) if agent.status != crate::db::AgentStatus::Terminated => Ok(()),
        Ok(_) => Err("Cannot publish an app for a missing or terminated agent".into()),
        Err(_) => Err("App publication requires a verified live agent".into()),
    }
}

pub(crate) async fn finish_publication(
    pool: &sqlx::SqlitePool,
    registry: &crate::api::demos::DemoRegistry,
    agent_id: &str,
    id: &str,
    epoch: crate::api::demos::PublicationEpoch,
) -> Result<(), String> {
    if let Err(error) = require_live_agent(pool, agent_id).await {
        registry.stop(id);
        return Err(error);
    }
    if !registry.registration_current(agent_id, id, epoch) {
        registry.stop(id);
        return Err("Agent or app lifecycle changed during publication".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_and_private_origin_result_name_every_allowed_cdn() {
        let description = tool().description.unwrap();
        for cdn in crate::api::demos::origin::SCRIPT_CDNS {
            let host = cdn.trim_start_matches("https://").trim_end_matches('/');
            assert!(description.contains(host), "{host}");
            assert!(limitations(true).contains(host), "{host}");
            assert!(!limitations(false).contains(host), "{host}");
        }
        assert!(limitations(false).contains("no cookies/storage"));
    }

    #[test]
    fn no_destination_or_caller_attribution_can_be_registered() {
        for extra in [
            "url",
            "host",
            "port",
            "agent_id",
            "namespace",
            "operator_token",
        ] {
            let input = json!({"command": "app", extra: "untrusted"});
            assert!(serde_json::from_value::<Input>(input).is_err(), "{extra}");
        }
        assert!(
            serde_json::from_value::<Input>(json!({"command": "app", "working_dir": "app"}))
                .is_ok()
        );
    }
}
