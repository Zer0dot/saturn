use super::{delete, get};
use crate::models::{HostGrantEntry, McpCommandEntry};

pub async fn fetch_host_grants() -> Result<Vec<HostGrantEntry>, String> {
    get("host-grants").json("fetch_host_grants").await
}

/// Revokes every address approved for `host` on this agent. `host` is
/// percent-encoded — grants for IPv6 are stored bracketed (`[fd00::1]`).
pub async fn revoke_host_grant(agent_id: &str, host: &str) -> Result<(), String> {
    let encoded = js_sys::encode_uri_component(host)
        .as_string()
        .unwrap_or_else(|| host.to_string());
    delete(format!("agents/{agent_id}/host-grants?host={encoded}"))
        .verbose()
        .unit("revoke_host_grant")
        .await
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn fetch_mcp_commands() -> Result<Vec<McpCommandEntry>, String> {
    get("settings/mcp-commands")
        .json("fetch_mcp_commands")
        .await
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn remove_mcp_command(path: &str) -> Result<(), String> {
    let encoded = js_sys::encode_uri_component(path)
        .as_string()
        .unwrap_or_else(|| path.to_string());
    delete(format!("settings/mcp-commands?path={encoded}"))
        .verbose()
        .unit("remove_mcp_command")
        .await
}
