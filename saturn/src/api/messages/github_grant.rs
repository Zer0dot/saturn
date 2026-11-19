//! Approval wiring for the `request_github_repo` tool.
//!
//! On "Approve" for a `github_repo_grant` callback, records the repo in the
//! asking agent's extras (already validated at request time). Only whoever
//! may grant repositories (`GithubAction::GrantRepo`) can approve: anyone
//! else's approval is recorded as [`NOT_APPROVED`] before anything is
//! written. Other answers are no-ops; unlike credential callbacks, these are
//! NOT redacted for the agent.

use crate::api::auth_github::authz::{authorize_github, Decision, GithubAction, GithubScope};
use crate::api::AppState;
use crate::db;
use axum::response::Response;
use serde::Deserialize;

/// `purpose_ref` payload written by the tool: the validated repo id + name,
/// and the installation it was validated against.
#[derive(Deserialize)]
struct GrantRef {
    repo_id: i64,
    full_name: String,
    installation_id: Option<i64>,
}

/// The answer recorded, shown to the approver and delivered to the agent
/// when an approval is refused.
pub(super) const NOT_APPROVED: &str =
    "Not approved: only the person who connected GitHub can approve repo access.";

fn approves(payload: &str) -> bool {
    payload.trim().eq_ignore_ascii_case("approve")
}

/// [`NOT_APPROVED`] if `payload` approves but `approver` may not grant
/// repositories here. Checked before the callback is claimed, so a refused
/// approval writes nothing but its answer.
pub(super) async fn refused_approval(
    state: &AppState,
    approver: &db::User,
    payload: &str,
) -> Result<Option<&'static str>, Response> {
    if !approves(payload) {
        return Ok(None);
    }
    let action = GithubAction::GrantRepo;
    match authorize_github(state, approver, action, GithubScope::of(state)).await {
        Ok(Decision::Allow) => Ok(None),
        Ok(Decision::Deny(reason)) => {
            tracing::info!(
                ?reason,
                "github_repo_grant: approver may not grant; refused"
            );
            Ok(Some(NOT_APPROVED))
        }
        Err(e) => Err(super::super::db_error(e)),
    }
}

/// Apply (or ignore) a repo-grant approval for `agent_id` (the asker); the
/// approver was authorized by [`refused_approval`].
/// `Err` only on DB failure; bad/missing payload or non-approval → `Ok(())`.
pub(super) async fn handle_github_repo_grant(
    state: &AppState,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    if !approves(payload) {
        return Ok(());
    }
    let Some(raw) = callback.purpose_ref.as_deref() else {
        tracing::warn!("github_repo_grant callback missing purpose_ref");
        return Ok(());
    };
    let grant: GrantRef = match serde_json::from_str(raw) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!("github_repo_grant purpose_ref unparseable: {e}");
            return Ok(());
        }
    };

    let installation = match db::get_github_installation(&state.pool).await {
        Ok(installation) => installation,
        Err(e) => return Err(super::super::db_error(e)),
    };
    // The repo was validated against one installation; a later one may not have it.
    let Some(installation) = installation.filter(|installation| {
        grant
            .installation_id
            .is_none_or(|id| id == installation.installation_id)
    }) else {
        tracing::info!("github_repo_grant: installation changed since the request; not granted");
        return Ok(());
    };
    let repo = db::GithubRepo {
        id: grant.repo_id,
        full_name: grant.full_name,
    };
    let default_canvas = state.config.github.canvas_id == db::DEFAULT_CANVAS_ID;
    if let Err(e) = db::grant_agent_repo(
        &state.pool,
        installation.installation_id,
        default_canvas,
        agent_id,
        &repo,
    )
    .await
    {
        return Err(super::super::db_error(e));
    }
    tracing::info!(
        agent_id = %agent_id,
        repo = %repo.full_name,
        "github_repo_grant: access granted to agent"
    );
    Ok(())
}
