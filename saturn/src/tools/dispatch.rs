//! Tool-call dispatch: routes a named tool call to its handler, plus the
//! name-validation machinery and per-path file locks that dispatch relies on.

use futures::future::BoxFuture;
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::Mutex as AsyncMutex;

pub(crate) use super::create_mcp_integration::check_new_mcp_name;
use super::{http_integration, registry, Args, ToolContext, ToolResult};

type FileLocks = Mutex<HashMap<String, Arc<AsyncMutex<()>>>>;
static FILE_LOCKS: LazyLock<FileLocks> = LazyLock::new(Default::default);

/// Validates tool_name format; rejects `mcp_` prefix — reserved for MCP
/// dispatch (`mcp_<name>_<tool>`) to avoid colliding with `execute_tool`.
pub(crate) fn validate_tool_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("tool_name must not be empty");
    }
    if name.len() > 64 {
        return Err("tool_name must be 64 characters or fewer");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(
            "tool_name must contain only alphanumeric characters, underscores, and hyphens",
        );
    }
    if name.starts_with("mcp_") {
        return Err("tool_name prefix 'mcp_' is reserved for MCP integrations");
    }
    Ok(())
}

/// Validates tool_name: format + built-in + per-agent collision checks.
/// Shared by REST POST and create_http_integration — must stay in lockstep
/// or one path can mint a duplicate tool_name the other rejects.
pub async fn validate_http_integration_tool_name(
    pool: &SqlitePool,
    agent_id: &str,
    tool_name: &str,
) -> Result<(), String> {
    validate_tool_name(tool_name)?;
    if registry::spec(tool_name).is_some() {
        return Err(format!(
            "Tool name '{}' collides with a built-in tool",
            tool_name
        ));
    }
    // A duplicate tool_name would silently shadow an entry at dispatch.
    let existing = crate::db::get_integrations_for_agent(pool, agent_id)
        .await
        .map_err(|error| format!("DB error checking tool names: {error}"))?;
    if existing
        .iter()
        .any(|row| row.config.opt_str("tool_name") == Some(tool_name))
    {
        return Err(format!(
            "You already have an integration with tool_name '{}'",
            tool_name
        ));
    }
    Ok(())
}

/// Per-path async mutex serializing file writes. Unreferenced entries are
/// swept whenever the map size is a multiple of 64.
pub(crate) fn file_lock(path: &str) -> Arc<AsyncMutex<()>> {
    let mut map = FILE_LOCKS.lock().unwrap();
    let arc = map
        .entry(path.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone();
    if map.len().is_multiple_of(64) {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    arc
}

/// A whole-args payload that arrived as a JSON-encoded string (some
/// OpenAI-compat models double-encode; genai's resilient parse forwards it
/// verbatim): re-parse when it yields an object — top-level args must be an
/// object, so this can never misread a legitimate string value.
pub fn repair_stringified_args(args: &Value) -> Option<Value> {
    let s = args.as_str()?;
    let parsed: Value = serde_json::from_str(s).ok()?;
    parsed.is_object().then_some(parsed)
}

#[derive(Default)]
pub(crate) struct ToolActivity {
    pub shown_integrations: Vec<String>,
    pub awaiting_authorization: Vec<String>,
}

#[derive(Default)]
pub(crate) enum DispatchState {
    #[default]
    NotStarted,
    Unknown,
    Shell(std::sync::Arc<super::shell_sessions::Session>),
}

#[derive(Default)]
pub(crate) struct Receipt<'a> {
    pub call_id: &'a str,
    pub state: DispatchState,
}

/// One builtin tool call, as dispatch hands it to the tool's handler.
pub(crate) struct Call<'a, 'r> {
    pub ctx: &'a ToolContext<'a>,
    pub name: &'a str,
    pub args: &'a Value,
    pub activity: Option<&'a mut ToolActivity>,
    pub receipt: &'a mut Receipt<'r>,
}

pub(crate) type Run = for<'a, 'r> fn(Call<'a, 'r>) -> BoxFuture<'a, ToolResult>;

/// Boxes a handler's future; the handler may return a `ToolResult` or a `ToolOut`.
pub(crate) fn finish<'a, R: Into<ToolResult>>(
    out: impl Future<Output = R> + Send + 'a,
) -> BoxFuture<'a, ToolResult> {
    Box::pin(async move { out.await.into() })
}

pub(crate) fn fail(message: &'static str) -> BoxFuture<'static, ToolResult> {
    Box::pin(std::future::ready(ToolResult::Error(message.into())))
}

/// Route built-in or attached tools without a chat activity sink.
pub async fn execute_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    execute_tool_with_activity(ctx, name, args, None, None, &mut Receipt::default()).await
}

pub(crate) async fn execute_tool_with_activity(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
    activity: Option<&mut ToolActivity>,
    effect: Option<&http_integration::EffectPin>,
    receipt: &mut Receipt<'_>,
) -> ToolResult {
    let repaired = repair_stringified_args(args);
    let args = repaired.as_ref().unwrap_or(args);
    let spec = registry::spec(name);
    if registry::fork_refused(name, ctx.ephemeral_parent_id.is_some(), ctx.is_skill_scout) {
        return ToolResult::Error(format!(
            "Tool '{}' is unavailable to ephemeral forks. You're a one-turn responder, not a state-changer — write your answer as your reply and end your turn; it goes back to whoever asked. Read-only tools (read_file, bash, web_search, ask_agent, search_agents, etc.) remain available.",
            name
        ));
    }
    if effect.is_some() && (spec.is_some() || ctx.mcp_namespace_map.contains_key(name)) {
        return ToolResult::Error("integration_target_changed".into());
    }
    if let Some(spec) = spec {
        let call = Call {
            ctx,
            name,
            args,
            activity,
            receipt,
        };
        return (spec.run)(call).await;
    }
    // MCP dispatch: `mcp_{integration}_{tool}` was injected per-turn;
    // namespace map holds (integration_id, original_name).
    if let Some((int_id, original_name)) = ctx.mcp_namespace_map.get(name) {
        return call_mcp(ctx, name, int_id, original_name, args, activity).await;
    }
    match ctx
        .injected_integrations
        .iter()
        .find(|n| n.config.opt_str("tool_name") == Some(name))
    {
        // Host grants follow the integration: a fork runs the parent's
        // injected tools, so it must read the parent's approvals or an
        // inherited private-host integration dead-ends (the fork can't
        // call request_private_host — it's on the ephemeral denylist).
        Some(node) => http_integration::exec_in_context(ctx, node, args, effect).await,
        None => ToolResult::Error(format!("Unknown tool: {}", name)),
    }
}

async fn call_mcp(
    ctx: &ToolContext<'_>,
    name: &str,
    int_id: &str,
    original_name: &str,
    args: &Value,
    activity: Option<&mut ToolActivity>,
) -> ToolResult {
    let arguments = match args {
        Value::Object(map) => Some(map.clone()),
        Value::Null => None,
        _ => {
            return ToolResult::Error(format!(
                "MCP tool '{}' arguments must be a JSON object, got {}",
                name,
                match args {
                    Value::Array(_) => "array",
                    Value::String(_) => "string",
                    Value::Number(_) => "number",
                    Value::Bool(_) => "bool",
                    _ => "other",
                }
            ));
        }
    };
    let call = if activity.is_some() && ctx.ephemeral_parent_id.is_none() {
        ctx.mcp
            .call_tool_for_agent(int_id, original_name, arguments)
            .await
    } else {
        ctx.mcp.call_tool(int_id, original_name, arguments).await
    };
    match call {
        // In-band tool error -> ToolResult::Error, not Success.
        Ok(result) if matches!(result.is_error, Some(true)) => {
            let text = serde_json::to_string(&result.content)
                .unwrap_or_else(|_| "<unserializable error content>".into());
            ToolResult::Error(format!("MCP tool reported error: {}", text))
        }
        // Text-only; binary blocks not surfaced yet.
        Ok(result) => match serde_json::to_value(&result) {
            Ok(v) => ToolResult::Success(v),
            Err(e) => ToolResult::Error(format!(
                "MCP tool returned ok but result didn't serialize: {}",
                e
            )),
        },
        Err(crate::mcp::McpError::NeedsAuthorization(msg)) => {
            if let Some(activity) = activity.filter(|_| ctx.ephemeral_parent_id.is_none()) {
                activity.awaiting_authorization.push(int_id.to_string());
                ToolResult::Error("The integration needs authorization in chat. End your turn; Saturn will let you know when it connects.".into())
            } else {
                ToolResult::Error(msg)
            }
        }
        Err(crate::mcp::McpError::NotRegistered(_)) => ToolResult::Error(format!(
            "The MCP server of '{name}' is not connected, so nothing was sent. Saturn may \
             still be reconnecting it: try again later, or ask the user to check the integration."
        )),
        Err(e) => ToolResult::Error(format!(
            "MCP call failed (transport / server error): {}. The integration may have \
             crashed or never connected; check its status and recreate if needed.",
            e
        )),
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use crate::events::EventBus;
    use crate::tools::{ToolContext, ToolError, ToolOut, ToolResult};
    use serde_json::Value;

    /// Owns everything a [`ToolContext`] borrows, for tool-level tests.
    pub(crate) struct Fixture {
        pub(crate) pool: sqlx::SqlitePool,
        config: crate::config::Config,
        tiers: crate::config::ResolvedTiers,
        pub(crate) events: EventBus,
        key: crate::credentials::CredentialKey,
        mcp: crate::mcp::McpSupervisor,
        mcp_map: std::collections::HashMap<String, (String, String)>,
        interrupts: crate::InterruptMap,
        parked: crate::skills::sync_wait::SyncParked,
        watchers: crate::watcher::WatcherRuntime,
        sandbox: crate::tools::sandbox::SandboxPolicy,
        protected: crate::tools::protected::ProtectedPaths,
    }

    impl Fixture {
        pub(crate) async fn new() -> Self {
            Self::with_pool(crate::test_support::pool().await)
        }

        pub(crate) fn with_pool(pool: sqlx::SqlitePool) -> Self {
            let config = crate::config::Config::default();
            Self {
                tiers: config.resolve_tiers().unwrap(),
                config,
                events: EventBus::channel(64).0,
                key: crate::credentials::CredentialKey::from_secret("tool fixture"),
                mcp: crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
                mcp_map: Default::default(),
                interrupts: Default::default(),
                parked: crate::skills::sync_wait::new_parked(),
                watchers: crate::watcher::WatcherRuntime::new(),
                sandbox: Default::default(),
                protected: Default::default(),
                pool,
            }
        }

        pub(crate) fn ctx<'a>(&'a self, agent_id: &'a str) -> ToolContext<'a> {
            ToolContext {
                pool: &self.pool,
                agent_id,
                config: &self.config.tools,
                workspace: &self.config.workspace,
                limits: &self.config.limits,
                skills: &self.config.skills,
                mcp_config: &self.config.mcp,
                api: &self.config.api,
                events: &self.events,
                sandbox: &self.sandbox,
                protected_paths: &self.protected,
                uploads_dir: "",
                injected_integrations: &[],
                resolved_tiers: &self.tiers,
                workspace_dir: None,
                shared_dir: None,
                github: None,
                github_config: &self.config.github,
                credential_key: &self.key,
                mcp: &self.mcp,
                demos: Default::default(),
                mcp_namespace_map: &self.mcp_map,
                ephemeral_parent_id: None,
                is_skill_scout: false,
                interrupt_map: &self.interrupts,
                sync_parked: &self.parked,
                watcher_runtime: &self.watchers,
            }
        }

        pub(crate) async fn run(&self, agent_id: &str, tool: &str, args: Value) -> ToolOut {
            match super::execute_tool(&self.ctx(agent_id), tool, &args).await {
                ToolResult::Success(value) => Ok(value),
                ToolResult::Error(error) => Err(ToolError(error)),
                ToolResult::SuccessWithBinary(..) => panic!("{tool} returned binary"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{finish, fixture::Fixture, repair_stringified_args};
    use crate::tools::{execute_tool, ToolContext, ToolError, ToolOut, ToolResult};
    use serde_json::json;

    async fn error(ctx: &ToolContext<'_>, name: &str) -> String {
        match execute_tool(ctx, name, &json!({})).await {
            ToolResult::Error(message) => message,
            _ => panic!("{name} did not fail"),
        }
    }

    #[tokio::test]
    async fn dispatch_reaches_each_hand_wired_handler_and_the_fork_gate() {
        let f = Fixture::new().await;
        let mut ctx = f.ctx("no-such-agent");
        for (name, expected) in [
            (
                "request_tool_approval",
                "Tool approval requires the active turn's blocked call",
            ),
            ("enter_workstream", "Missing 'workstream_id'"),
            ("exit_workstream", "Agent not found"),
            ("invite_to_workstream", "Missing 'to_agent'"),
            (
                "show_integrations",
                "This tool needs a chat to show integrations",
            ),
            ("recursive_remove", "Private workspace cleanup unavailable"),
        ] {
            assert_eq!(error(&ctx, name).await, expected, "{name}");
        }

        ctx.ephemeral_parent_id = Some("parent");
        for (is_scout, name, refused) in [
            (false, "write_file", true),
            (false, "create_skill", true),
            (true, "write_file", true),
            (true, "create_skill", false),
        ] {
            ctx.is_skill_scout = is_scout;
            let message = error(&ctx, name).await;
            let refusal = format!("Tool '{name}' is unavailable to ephemeral forks.");
            assert_eq!(message.starts_with(&refusal), refused, "{name}: {message}");
        }
    }

    #[tokio::test]
    async fn handlers_may_return_a_tool_result_or_a_tool_out() {
        let ok: ToolOut = Ok(json!({"status": "done"}));
        let ok = finish(async { ok }).await;
        assert!(matches!(ok, ToolResult::Success(v) if v == json!({"status": "done"})));
        let missing: ToolOut = Err("Missing 'x'".into());
        let missing = finish(async { missing }).await;
        assert!(matches!(missing, ToolResult::Error(m) if m == "Missing 'x'"));
        let legacy = finish(async { ToolResult::Error("legacy".into()) }).await;
        assert!(matches!(legacy, ToolResult::Error(m) if m == "legacy"));
        let db = ToolError::from(sqlx::Error::RowNotFound);
        assert_eq!(db.0, format!("DB error: {}", sqlx::Error::RowNotFound));
    }

    #[test]
    fn repairs_only_a_string_that_parses_to_an_object() {
        // Whole args double-encoded by the model.
        let broken = json!("{\"questions\": [{\"question\": \"Which?\"}]}");
        let repaired = repair_stringified_args(&broken).expect("repaired");
        assert!(repaired["questions"].is_array());

        // A string parsing to a non-object must NOT be repaired: top-level
        // args are always an object, anything else is a genuine model error.
        assert!(repair_stringified_args(&json!("[1,2,3]")).is_none());
        assert!(repair_stringified_args(&json!("not json")).is_none());
        assert!(repair_stringified_args(&json!("42")).is_none());
        // Already-structured args pass through untouched.
        assert!(repair_stringified_args(&json!({"a": 1})).is_none());
        assert!(repair_stringified_args(&json!(null)).is_none());
    }
}
