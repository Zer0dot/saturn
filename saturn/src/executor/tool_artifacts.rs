//! The tools a turn offers and what dispatch needs to run them.
use super::{ExecutorContext, ExecutorError};
use crate::context::ingress::{self, RequestTools};
use crate::db::{self, Agent, Integration};
use crate::tools;
use genai::adapter::AdapterKind;
use std::collections::{HashMap, HashSet};
use tracing::warn;

/// One definition set with its request cost, measured once per set.
pub(super) struct ToolArtifacts {
    pub(super) request: RequestTools,
    pub(super) integrations: Vec<Integration>,
    /// Namespaced `mcp_*` name to `(integration_id, tool name)`.
    pub(super) mcp: HashMap<String, (String, String)>,
    /// Tools whose schema carries the task-description field.
    pub(super) labeled: HashSet<String>,
}

impl ExecutorContext {
    pub(super) async fn tool_artifacts(
        &self,
        agent: &Agent,
    ) -> Result<ToolArtifacts, ExecutorError> {
        let (definitions, integrations, mcp, labeled) = self.build_tool_artifacts(agent).await;
        let request = RequestTools::new(definitions)?;
        ingress::check_request_bytes(&[], &request, self.input_budget())?;
        Ok(ToolArtifacts {
            request,
            integrations,
            mcp,
            labeled,
        })
    }

    /// Per-turn tool catalog (builtin + HTTP-integration + namespaced MCP
    /// tools) and the namespaced → `(integration_id, name)` map for `mcp_*`.
    pub(crate) async fn build_tool_artifacts(
        &self,
        agent: &Agent,
    ) -> (
        Vec<genai::chat::Tool>,
        Vec<Integration>,
        HashMap<String, (String, String)>,
        HashSet<String>,
    ) {
        let private = self.workspace_dir.is_some() && self.shared_dir.is_some();
        let mut tools_def = tools::builtin_definitions(private).to_vec();
        // Colliding names cause a 400 loop: a later duplicate is dropped.
        let mut seen_tool_names: HashSet<String> = tools::builtin_tool_names()
            .iter()
            .map(|name| name.to_string())
            .collect();
        // Forks inherit the parent's integration tools (rows aren't copied)
        // so defs stay byte-identical for cache hits.
        let lookup_id = agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id);
        let injected_integrations = db::get_integrations_for_agent(&self.pool, lookup_id)
            .await
            .unwrap_or_default();
        for node in &injected_integrations {
            if let Some(tool) = tools::http_integration::derive_tool(node) {
                if !seen_tool_names.insert(tool.name.to_string()) {
                    warn!(
                        agent_id = %agent.id,
                        integration_id = %node.id,
                        integration_title = %node.title,
                        tool_name = %tool.name,
                        "duplicate tool name in agent's integration list — dropping the \
                         second; delete one of the colliding integrations to clean up"
                    );
                    continue;
                }
                tools_def.push(tool);
            }
        }
        // Unregistered MCP integrations are skipped and retried next build.
        let namespace = self.mcp.namespace(&injected_integrations).await;
        for name in &namespace.ambiguous {
            warn!(
                agent_id = %agent.id,
                tool_name = %name,
                "two MCP integrations both produce this tool name; dropping it"
            );
        }
        let mut mcp_namespace_map = HashMap::new();
        for (namespaced, integration_id, t) in &namespace.tools {
            if !seen_tool_names.insert(namespaced.clone()) {
                warn!(
                    agent_id = %agent.id,
                    integration_id = %integration_id,
                    tool_name = %namespaced,
                    "MCP tool name shadows another tool; dropping it"
                );
                continue;
            }
            tools_def.push(crate::mcp::translate_tool_as(namespaced, t));
            mcp_namespace_map.insert(
                namespaced.clone(),
                (integration_id.clone(), t.name.to_string()),
            );
        }
        if matches!(
            AdapterKind::from_model(self.model.as_str()),
            Ok(AdapterKind::OpenAIResp)
        ) {
            // Optional tool arguments must not inherit Responses' strict default.
            for tool in &mut tools_def {
                tool.strict.get_or_insert(false);
            }
        }
        let task_metadata_tools = tools::task_metadata::decorate(&mut tools_def);
        (
            tools_def,
            injected_integrations,
            mcp_namespace_map,
            task_metadata_tools,
        )
    }
}
