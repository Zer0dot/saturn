//! Tool dispatch against running MCP integrations: catalog snapshots,
//! `call_tool` forwarding, and MCP→`genai::chat::Tool` translation.

use rmcp::model::{CallToolRequestParams, CallToolResult, Tool as McpTool};
use serde_json::Value as JsonValue;

use super::{McpError, McpSupervisor};

impl McpSupervisor {
    /// Tool-catalog snapshot; cloned to avoid holding the lock across await.
    pub async fn list_tools(&self, integration_id: &str) -> Result<Vec<McpTool>, McpError> {
        let handles = self.inner.handles.read().await;
        let handle = handles
            .get(integration_id)
            .ok_or_else(|| McpError::NotRegistered(integration_id.to_string()))?;
        Ok(handle.tools.clone())
    }

    /// Invokes an MCP tool; drops the lock before awaiting so calls don't serialize.
    pub async fn call_tool(
        &self,
        integration_id: &str,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, McpError> {
        self.call_tool_with_origin(integration_id, tool_name, arguments, false)
            .await
    }

    pub async fn call_tool_for_agent(
        &self,
        integration_id: &str,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, McpError> {
        self.call_tool_with_origin(integration_id, tool_name, arguments, true)
            .await
    }

    async fn call_tool_with_origin(
        &self,
        integration_id: &str,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, JsonValue>>,
        inline: bool,
    ) -> Result<CallToolResult, McpError> {
        let snapshot = {
            let handles = self.inner.handles.read().await;
            handles.get(integration_id).map(|handle| {
                (
                    handle.running.peer().clone(),
                    handle.needs_auth.clone(),
                    handle.secrets.clone(),
                )
            })
        };
        let Some((peer, needs_auth, secrets)) = snapshot else {
            return Err(self
                .authorization_error(integration_id)
                .await
                .unwrap_or_else(|| McpError::NotRegistered(integration_id.to_string())));
        };
        let result = self
            .call_peer(
                integration_id,
                peer,
                needs_auth,
                tool_name,
                arguments,
                inline,
            )
            .await;
        if secrets.is_empty() {
            return result;
        }
        use super::remote::url_secret::{redact, redact_json};
        match result {
            Ok(result) => {
                let value = serde_json::to_value(&result)
                    .map_err(|e| McpError::Redacted(format!("unreadable tool result: {e}")))?;
                serde_json::from_value(redact_json(value, &secrets))
                    .map_err(|e| McpError::Redacted(format!("unreadable tool result: {e}")))
            }
            Err(e @ (McpError::NeedsAuthorization(_) | McpError::CallTimeout(_))) => Err(e),
            Err(e) => Err(McpError::Redacted(redact(&e.to_string(), &secrets))),
        }
    }

    async fn call_peer(
        &self,
        integration_id: &str,
        peer: rmcp::Peer<rmcp::RoleClient>,
        needs_auth: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, JsonValue>>,
        inline: bool,
    ) -> Result<CallToolResult, McpError> {
        let mut params = CallToolRequestParams::new(tool_name.to_string());
        params.arguments = arguments;
        let limit = self.timing().call;
        let result = match tokio::time::timeout(limit, peer.call_tool(params)).await {
            Ok(result) => result.map_err(McpError::Service),
            Err(_) => Err(McpError::CallTimeout(limit.as_secs())),
        };
        if let (Err(_), Some(flag)) = (&result, &needs_auth) {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(parked) = self
                    .park_for_authorization(integration_id, flag, inline)
                    .await
                {
                    return Err(parked);
                }
            }
        }
        result
    }
}

/// Translates an MCP `Tool` into `genai::chat::Tool`, preserving the name verbatim.
pub fn translate_tool(t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let mut tool = genai::chat::Tool::new(t.name.to_string()).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}

/// Namespaced as `mcp_{integration}_{tool}`; unique per agent, capped 64 chars.
pub fn translate_tool_namespaced(integration_name: &str, t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let namespaced = format!("mcp_{}_{}", integration_name, t.name);
    let mut tool = genai::chat::Tool::new(namespaced).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}

/// An agent's namespaced MCP tools. A name two catalogs both produce is
/// ambiguous: it dispatches to neither and approval fails it closed.
#[derive(Debug, Default)]
pub struct McpNamespace {
    /// `(namespaced, integration_id, tool)` in integration order.
    pub tools: Vec<(String, String, McpTool)>,
    pub ambiguous: std::collections::HashSet<String>,
}

impl McpNamespace {
    /// Builds the namespace from each integration's `(id, title, catalog)`.
    pub fn from_catalogs<'a>(
        catalogs: impl IntoIterator<Item = (&'a str, &'a str, Vec<McpTool>)>,
    ) -> Self {
        let mut tools = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut ambiguous = std::collections::HashSet::new();
        for (id, title, catalog) in catalogs {
            for tool in catalog {
                let name = format!("mcp_{title}_{}", tool.name);
                if !seen.insert(name.clone()) {
                    ambiguous.insert(name.clone());
                }
                tools.push((name, id.to_string(), tool));
            }
        }
        tools.retain(|(name, _, _)| !ambiguous.contains(name));
        Self { tools, ambiguous }
    }

    /// The integration a namespaced name dispatches to.
    pub fn owner(&self, name: &str) -> Option<&str> {
        self.tools
            .iter()
            .find(|(namespaced, _, _)| namespaced == name)
            .map(|(_, id, _)| id.as_str())
    }
}

impl McpSupervisor {
    /// Resolves `rows`' MCP integrations against their live catalogs; rows
    /// that are not registered contribute no tools.
    pub async fn namespace(&self, rows: &[crate::db::Integration]) -> McpNamespace {
        let mut catalogs = Vec::new();
        for row in rows.iter().filter(|row| row.kind == "mcp") {
            if let Ok(tools) = self.list_tools(&row.id).await {
                catalogs.push((row.id.as_str(), row.title.as_str(), tools));
            }
        }
        McpNamespace::from_catalogs(catalogs)
    }
}

/// `t` under an already-resolved namespaced name.
pub fn translate_tool_as(name: &str, t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let mut tool = genai::chat::Tool::new(name.to_string()).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}

#[cfg(test)]
mod namespace_tests {
    use super::*;

    fn tool(name: &str) -> McpTool {
        serde_json::from_value(serde_json::json!({"name": name, "inputSchema": {"type": "object"}}))
            .unwrap()
    }

    #[test]
    fn only_names_two_catalogs_both_produce_are_ambiguous() {
        let ns = McpNamespace::from_catalogs([
            ("a", "lin", vec![tool("issues"), tool("x_teams")]),
            ("b", "lin_x", vec![tool("issues"), tool("teams")]),
        ]);
        assert_eq!(ns.owner("mcp_lin_issues"), Some("a"));
        assert_eq!(ns.owner("mcp_lin_x_issues"), Some("b"));
        assert_eq!(ns.owner("mcp_lin_x_teams"), None);
        assert!(ns.ambiguous.contains("mcp_lin_x_teams"));
        assert_eq!(ns.ambiguous.len(), 1);
    }
}
