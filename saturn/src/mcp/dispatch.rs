//! Tool dispatch against running MCP integrations: catalog snapshots,
//! `call_tool` forwarding, and translation of MCP tools into Saturn's
//! `genai::chat::Tool` shape.

use rmcp::model::{CallToolRequestParams, CallToolResult, Tool as McpTool};
use serde_json::Value as JsonValue;

use super::{McpError, McpSupervisor};

impl McpSupervisor {
    /// Snapshot of an integration's tool catalog. Returned by reference clone
    /// so the read lock isn't held across an `await` boundary in callers.
    pub async fn list_tools(&self, integration_id: &str) -> Result<Vec<McpTool>, McpError> {
        let handles = self.inner.handles.read().await;
        let handle = handles
            .get(integration_id)
            .ok_or_else(|| McpError::NotRegistered(integration_id.to_string()))?;
        Ok(handle.tools.clone())
    }

    /// Invoke an MCP tool by name. Forwards the result verbatim — the caller
    /// is responsible for translating `CallToolResult` into Saturn's `ToolResult`.
    ///
    /// Concurrency: clones the `Peer<RoleClient>` (cheap, internally `Arc`-
    /// backed in rmcp) and drops the supervisor's read lock *before* awaiting
    /// the actual tool call. Without this, calls to different integrations
    /// would serialize behind a single read lock for the duration of the
    /// slowest in-flight tool call.
    pub async fn call_tool(
        &self,
        integration_id: &str,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, McpError> {
        let peer = {
            let handles = self.inner.handles.read().await;
            let handle = handles
                .get(integration_id)
                .ok_or_else(|| McpError::NotRegistered(integration_id.to_string()))?;
            handle.running.peer().clone()
        };
        let mut params = CallToolRequestParams::new(tool_name.to_string());
        params.arguments = arguments;
        peer.call_tool(params).await.map_err(McpError::Service)
    }
}

/// Translate an `rmcp::model::Tool` into Saturn's `genai::chat::Tool` shape,
/// preserving the server's tool name verbatim. Used by tests and as the base
/// for [`translate_tool_namespaced`].
pub fn translate_tool(t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let mut tool = genai::chat::Tool::new(t.name.to_string()).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}

/// Translate + namespace for per-turn injection into the agent's tool list.
/// Name format: `mcp_{integration_name}_{tool_name}`. Two MCP integrations on
/// one agent must have unique `name` values (validated at creation time, see
/// `create_mcp_integration` tool); within one server the tool catalog is the
/// server's own namespace.
///
/// Total length cap matches `validate_tool_name`'s 64-char limit; callers
/// should reject at creation time so this function doesn't have to truncate.
pub fn translate_tool_namespaced(integration_name: &str, t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let namespaced = format!("mcp_{}_{}", integration_name, t.name);
    let mut tool = genai::chat::Tool::new(namespaced).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}
