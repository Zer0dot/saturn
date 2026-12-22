//! request_github_repo tool: ask the user to grant this agent one GitHub repo.
//! The repo is validated against the App installation now; on "Approve" the
//! server adds it to the agent's extras (`api::messages::github_grant`).

use super::{Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let repo = args
        .opt_str("repo")
        .ok_or("Missing 'repo' (owner/name)")?
        .trim();
    if !repo.contains('/') {
        return Err("'repo' must be in owner/name form, e.g. 'acme/backend'".into());
    }

    // PAT auth has no per-repo grants: the token's own scope is the boundary.
    // A DB error fails closed rather than proceeding into the App grant flow.
    let pat = db::get_github_pat(ctx.pool)
        .await
        .map_err(|e| format!("Failed to read GitHub auth state: {e}"))?;
    if pat.is_some_and(|pat| pat.active) {
        return Ok(json!({
            "status": "already_accessible",
            "note": "GitHub uses a personal access token on this canvas — every repo the token can reach is already accessible; there is nothing to grant."
        }));
    }

    let inst = db::get_github_installation(ctx.pool)
        .await
        .map_err(|e| format!("Failed to read GitHub installation: {e}"))?
        .ok_or("No GitHub App is connected. Ask the user to connect GitHub in settings first.")?;
    let default_canvas = ctx.github_config.canvas_id == db::DEFAULT_CANVAS_ID;
    let scope = db::get_repo_scope(ctx.pool, inst.installation_id, default_canvas)
        .await
        .map_err(|e| format!("Failed to read the GitHub repo pool: {e}"))?;
    if scope.mode == db::RepoPoolMode::All {
        return Ok(json!({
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
                return Err("The stored GitHub App key could not be read on this server.".into())
            }
            github_app::Resolve::NotProvisioned => {
                return Err(
                    "No GitHub App is configured on this server. Ask the user to set it up first."
                        .into(),
                )
            }
        };
    let universe = github_app::list_installation_repositories(
        &creds,
        inst.installation_id,
        github_app::now_secs(),
    )
    .await
    .map_err(|e| format!("Could not list installed repositories: {e}"))?;
    let Some(found) = universe
        .into_iter()
        .find(|r| r.full_name.eq_ignore_ascii_case(repo))
    else {
        return Err(format!(
            "'{repo}' is not part of the GitHub App installation. Ask the user to install the App \
             on it (or check the owner/name spelling)."
        )
        .into());
    };

    let in_pool = scope.repos.iter().any(|r| r.id == found.id);
    let already_extra = db::get_agent_repo_extras(ctx.pool, ctx.agent_id)
        .await
        .unwrap_or_default()
        .iter()
        .any(|r| r.id == found.id);
    if in_pool || already_extra {
        return Ok(json!({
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
    let question = match args.opt_str("reason").map(str::trim) {
        Some(r) if !r.is_empty() => format!(
            "Grant write access to {} for this agent? Reason: {r}",
            found.full_name
        ),
        _ => format!("Grant write access to {} for this agent?", found.full_name),
    };
    let options = vec!["Approve".to_string(), "Deny".to_string()];
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };
    let callback = db::create_callback(
        ctx.pool,
        db::NewCallback {
            question: Some(&question),
            options: Some(&options),
            purpose: Some(PURPOSE),
            purpose_ref: Some(&purpose_ref),
            ..db::NewCallback::new(
                &db::MessageSender::Agent(ctx.agent_id.to_string()),
                None,
                3600,
            )
        },
    )
    .await
    .map_err(|e| format!("Failed to create approval request: {e}"))?;
    events::emit(ctx.events, SystemEvent::callback_created(&callback));
    events::emit(
        ctx.events,
        SystemEvent::ask_user(ctx.agent_id, agent_title, &callback),
    );
    info!(
        agent_id = %ctx.agent_id,
        callback_id = %callback.id,
        repo = %found.full_name,
        "request_github_repo: approval requested"
    );
    Ok(json!({
        "status": "approval_requested",
        "repo": found.full_name,
        "callback_id": callback.id,
        "note": "You will receive the user's Approve/Deny answer as a CallbackResponse message. Continue with other work."
    }))
}
