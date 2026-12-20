//! request_github_repo tool — ask the human user to grant this agent access to
//! a specific GitHub repository (added to the agent's per-agent extras on
//! approval). An approval-gated `ask_user`: the repo is validated against the
//! App installation now, then a Approve/Deny callback is sent to the user. On
//! "Approve" the server records the grant (see `api::messages::github_grant`).

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::github_app;
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

/// Persisted in `callbacks.purpose`; matched on callback-response to run the
/// grant. Stable — changing it is a breaking migration.
pub const PURPOSE: &str = "github_repo_grant";

pub fn tool() -> Tool {
    Tool::new("request_github_repo")
        .with_description(
            "Ask the human user to grant you write access to a specific GitHub repository \
             (in `owner/name` form). Use this when you need to act on a repo you don't already \
             have access to. The request is delivered asynchronously — you will NOT get the \
             answer this turn; it arrives later as a CallbackResponse (Approve/Deny). On \
             approval the repo is added to your access; until then, operations on it fail with \
             a permissions error.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "repo": {
                    "type": "string",
                    "description": "The repository in `owner/name` form (e.g. 'acme/backend'). Must be a repo the Saturn GitHub App is installed on."
                },
                "reason": {
                    "type": "string",
                    "description": "Optional short reason shown to the user, e.g. 'to open a PR fixing the build'."
                }
            },
            "required": ["repo"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(repo) = args.get("repo").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'repo' (owner/name)".into());
    };
    let repo = repo.trim();
    if !repo.contains('/') {
        return ToolResult::Error("'repo' must be in owner/name form, e.g. 'acme/backend'".into());
    }
    let reason = args.get("reason").and_then(|v| v.as_str());

    // PAT auth has no per-repo grants: the token's own scope is the boundary.
    match db::get_github_pat(ctx.pool).await {
        Ok(Some(pat)) if pat.active => {
            return ToolResult::Success(json!({
                "status": "already_accessible",
                "note": "GitHub uses a personal access token on this canvas — every repo the token can reach is already accessible; there is nothing to grant."
            }));
        }
        Ok(_) => {}
        // Fail closed: a DB error must not proceed into the App grant flow.
        Err(e) => return ToolResult::Error(format!("Failed to read GitHub auth state: {e}")),
    }

    let inst = match db::get_github_installation(ctx.pool).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return ToolResult::Error(
                "No GitHub App is connected. Ask the user to connect GitHub in settings first."
                    .into(),
            )
        }
        Err(e) => return ToolResult::Error(format!("Failed to read GitHub installation: {e}")),
    };

    let default_canvas = ctx.github_config.canvas_id == db::DEFAULT_CANVAS_ID;
    let scope = match db::get_repo_scope(ctx.pool, inst.installation_id, default_canvas).await {
        Ok(scope) => scope,
        Err(e) => return ToolResult::Error(format!("Failed to read the GitHub repo pool: {e}")),
    };
    if scope.mode == db::RepoPoolMode::All {
        return ToolResult::Success(json!({
            "status": "already_accessible",
            "note": "GitHub access is unrestricted on this canvas — you can already act on every installed repo."
        }));
    }

    let creds =
        match github_app::resolve_app_credentials(ctx.pool, ctx.github_config, ctx.credential_key)
            .await
        {
            github_app::Resolve::Resolved(c) => c,
            github_app::Resolve::Unreadable => {
                return ToolResult::Error(
                    "The stored GitHub App key could not be read on this server.".into(),
                )
            }
            github_app::Resolve::NotProvisioned => {
                return ToolResult::Error(
                    "No GitHub App is configured on this server. Ask the user to set it up first."
                        .into(),
                )
            }
        };

    let universe = match github_app::list_installation_repositories(
        &creds,
        inst.installation_id,
        github_app::now_secs(),
    )
    .await
    {
        Ok(u) => u,
        Err(e) => return ToolResult::Error(format!("Could not list installed repositories: {e}")),
    };
    let Some(found) = universe
        .into_iter()
        .find(|r| r.full_name.eq_ignore_ascii_case(repo))
    else {
        return ToolResult::Error(format!(
            "'{repo}' is not part of the GitHub App installation. Ask the user to install the App \
             on it (or check the owner/name spelling)."
        ));
    };

    let in_pool = scope.repos.iter().any(|r| r.id == found.id);
    let already_extra = db::get_agent_repo_extras(ctx.pool, ctx.agent_id)
        .await
        .unwrap_or_default()
        .iter()
        .any(|r| r.id == found.id);
    if in_pool || already_extra {
        return ToolResult::Success(json!({
            "status": "already_accessible",
            "repo": found.full_name,
            "note": "You already have access to this repository."
        }));
    }

    // Carries validated id+name so approval skips a second GitHub call.
    let purpose_ref = json!({
        "repo_id": found.id,
        "full_name": found.full_name,
        "installation_id": inst.installation_id,
    })
    .to_string();
    let question = match reason {
        Some(r) if !r.trim().is_empty() => format!(
            "Grant write access to {} for this agent? Reason: {}",
            found.full_name,
            r.trim()
        ),
        _ => format!("Grant write access to {} for this agent?", found.full_name),
    };
    let options = vec!["Approve".to_string(), "Deny".to_string()];

    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    let callback = match db::create_callback(
        ctx.pool,
        db::NewCallback {
            question: Some(&question),
            options: Some(&options),
            purpose: Some(PURPOSE),
            purpose_ref: Some(&purpose_ref),
            ..db::NewCallback::new(
                &crate::db::MessageSender::Agent(ctx.agent_id.to_string()),
                None,
                3600,
            )
        },
    )
    .await
    {
        Ok(cb) => cb,
        Err(e) => return ToolResult::Error(format!("Failed to create approval request: {e}")),
    };

    events::emit(
        ctx.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: ctx.agent_id.to_string(),
            to: "user".to_string(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::AgentAskUser {
            agent_id: ctx.agent_id.to_string(),
            agent_title,
            callback_id: callback.id.clone(),
            question: question.clone(),
            options: options.clone(),
            sub_questions: Vec::new(),
            target_user: None,
            purpose: callback.purpose.clone(),
        },
    );

    info!(
        agent_id = %ctx.agent_id,
        callback_id = %callback.id,
        repo = %found.full_name,
        "request_github_repo: approval requested"
    );

    ToolResult::Success(json!({
        "status": "approval_requested",
        "repo": found.full_name,
        "callback_id": callback.id,
        "note": "You will receive the user's Approve/Deny answer as a CallbackResponse message. Continue with other work."
    }))
}
