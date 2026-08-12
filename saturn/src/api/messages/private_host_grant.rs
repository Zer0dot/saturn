//! Approval wiring for the `request_private_host` tool.
//!
//! On "Approve" for a `private_host_grant` callback, records the `(host, ip)`
//! pairs shown to the user in the asking agent's grants. Other answers are
//! no-ops. Addresses come from `purpose_ref` (resolved at request time), never
//! re-resolved here — approving what was displayed is the whole point.

use crate::api::AppState;
use crate::db;
use axum::response::Response;
use serde::Deserialize;

/// `purpose_ref` payload written by the tool: the host plus the addresses it
/// resolved to when the user was asked.
#[derive(Deserialize)]
struct GrantRef {
    host: String,
    ips: Vec<String>,
}

/// Apply (or ignore) a private-host approval for `agent_id` (the asker).
/// `Err` only on DB failure; bad/missing payload or non-approval → `Ok(())`.
pub(super) async fn handle_private_host_grant(
    state: &AppState,
    agent_id: &str,
    callback: &db::Callback,
    payload: &str,
) -> Result<(), Response> {
    if !payload.trim().eq_ignore_ascii_case("approve") {
        return Ok(());
    }
    let Some(raw) = callback.purpose_ref.as_deref() else {
        tracing::warn!("private_host_grant callback missing purpose_ref");
        return Ok(());
    };
    let grant: GrantRef = match serde_json::from_str(raw) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!("private_host_grant purpose_ref unparseable: {e}");
            return Ok(());
        }
    };
    if grant.ips.is_empty() {
        tracing::warn!("private_host_grant carries no addresses; nothing to grant");
        return Ok(());
    }
    // The tool refuses to raise a callback for these, and the guard rejects
    // them ahead of any grant lookup. Re-checked here so the invariant doesn't
    // depend on both of those staying correct in other files.
    if grant
        .ips
        .iter()
        .filter_map(|ip| ip.parse().ok())
        .any(|ip| crate::tools::ssrf_guard::is_hard_denied_ip(&ip))
    {
        tracing::warn!(
            host = %grant.host,
            "refusing private_host_grant carrying a hard-denied address"
        );
        return Ok(());
    }

    if let Err(e) = db::add_agent_host_grant(&state.pool, agent_id, &grant.host, &grant.ips).await {
        return Err(super::super::db_error(e));
    }
    crate::events::emit(
        &state.events,
        crate::events::SystemEvent::HostGrantGranted {
            agent_id: agent_id.to_string(),
            host: grant.host.clone(),
        },
    );
    tracing::info!(
        agent_id = %agent_id,
        host = %grant.host,
        addresses = %grant.ips.join(","),
        "private_host_grant: private host granted to agent"
    );
    Ok(())
}
