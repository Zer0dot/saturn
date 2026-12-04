//! On "Approve" for an `mcp_command_approval` callback, adds the binary path
//! shown to the user to the MCP command allowlist. Runs only on the user
//! answer route, so agent, system and schedule messages never approve.

use crate::api::AppState;
use crate::db;
use crate::mcp::command_allowlist;
use axum::response::Response;
use std::path::Path;

pub(super) async fn handle_mcp_command_grant(
    state: &AppState,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    if !payload.trim().eq_ignore_ascii_case("approve")
        || !command_allowlist::user_approval_enabled()
    {
        return Ok(());
    }
    let Some(path) = callback.purpose_ref.as_deref() else {
        return Ok(());
    };
    let canonical = std::fs::canonicalize(path).ok();
    let shared = command_allowlist::shared_agent_writable(
        state.config.mcp.native,
        Some(&state.config.uploads.dir),
    );
    if canonical.as_deref() != Some(Path::new(path))
        || command_allowlist::never_allowed(path, Path::new(path), &[]).is_some()
        || !command_allowlist::trusted(Path::new(path))
        || Path::new(path).starts_with("/nix/store")
        || shared
            .iter()
            .filter_map(|d| std::fs::canonicalize(d).ok())
            .any(|d| Path::new(path).starts_with(d))
    {
        tracing::warn!(path, "mcp_command_approval: path not approvable; ignored");
        return Ok(());
    }
    command_allowlist::add(&state.pool, path)
        .await
        .map_err(super::super::db_error)?;
    tracing::info!(path, "mcp_command_approval: binary added to MCP allowlist");
    Ok(())
}
