//! Approval wiring for the `request_github_repo` tool.
//!
//! When a user answers a `purpose = "github_repo_grant"` callback, this runs
//! before the agent-facing response is framed. On "Approve" it records the repo
//! in the asking agent's per-agent extras (validated at request time, so no
//! second GitHub call here). Any other answer is a no-op — the agent still sees
//! the verbatim answer (these callbacks are NOT redacted, unlike credentials).

use crate::api::AppState;
use crate::db;
use axum::response::Response;
use serde::Deserialize;

/// `purpose_ref` payload written by the tool: the validated repo id + name.
#[derive(Deserialize)]
struct GrantRef {
    repo_id: i64,
    full_name: String,
}

/// Apply (or ignore) a repo-grant approval. `agent_id` is the asking agent.
/// Returns `Err(Response)` only on an internal failure (DB write); an unparseable
/// `purpose_ref` or a non-approval answer resolves to `Ok(())`.
pub(super) async fn handle_github_repo_grant(
    state: &AppState,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    // Only "Approve" grants; Deny / anything else is a no-op.
    if !payload.trim().eq_ignore_ascii_case("approve") {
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

    let repo = db::GithubRepo {
        id: grant.repo_id,
        full_name: grant.full_name,
    };
    if let Err(e) = db::add_agent_repo_extra(&state.pool, agent_id, &repo).await {
        return Err(super::super::db_error(e));
    }
    tracing::info!(
        agent_id = %agent_id,
        repo = %repo.full_name,
        "github_repo_grant: access granted to agent"
    );
    Ok(())
}
