use super::{api_call, api_call_unit, delete, get, BASE_URL};
use crate::models::{HostGrantEntry, McpCommandEntry};

pub async fn fetch_host_grants() -> Result<Vec<HostGrantEntry>, String> {
    api_call(
        get(&format!("{BASE_URL}/host-grants")),
        None,
        "fetch_host_grants",
        false,
    )
    .await
}

/// Revokes every address approved for `host` on this agent. `host` is
/// percent-encoded — grants for IPv6 are stored bracketed (`[fd00::1]`).
pub async fn revoke_host_grant(agent_id: &str, host: &str) -> Result<(), String> {
    let encoded = js_sys::encode_uri_component(host)
        .as_string()
        .unwrap_or_else(|| host.to_string());
    api_call_unit(
        delete(&format!(
            "{BASE_URL}/agents/{agent_id}/host-grants?host={encoded}"
        )),
        None,
        "revoke_host_grant",
        true,
    )
    .await
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn fetch_mcp_commands() -> Result<Vec<McpCommandEntry>, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/mcp-commands")),
        None,
        "fetch_mcp_commands",
        false,
    )
    .await
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn remove_mcp_command(path: &str) -> Result<(), String> {
    let encoded = js_sys::encode_uri_component(path)
        .as_string()
        .unwrap_or_else(|| path.to_string());
    api_call_unit(
        delete(&format!("{BASE_URL}/settings/mcp-commands?path={encoded}")),
        None,
        "remove_mcp_command",
        true,
    )
    .await
}
