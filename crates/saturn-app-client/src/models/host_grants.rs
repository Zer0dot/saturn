use serde::Deserialize;

/// One approved `(agent, host, ip)` pair from `GET /host-grants`. The runtime
/// excludes terminated agents, so every row here is live reach.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HostGrantEntry {
    pub agent_id: String,
    pub agent_title: String,
    pub host: String,
    pub ip: String,
    pub granted_at: i64,
}

/// Bumped on every `host_grant.*` event. The Settings list is a `use_resource`
/// keyed on this, so an approval landing while the panel is open refreshes it
/// without holding the rows themselves in a context signal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostGrantsRevision(pub u32);

/// One user-approved absolute binary path from `GET /settings/mcp-commands`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub struct McpCommandEntry {
    pub path: String,
    pub added_at: i64,
}
