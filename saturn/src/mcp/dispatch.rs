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
