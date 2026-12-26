//! `create_mcp_integration` agent tool — registers an MCP server. Agent
//! supplies `name`/`command`/`env_credentials`; Saturn persists the row,
//! collects each credential via an `mcp_credential` callback + `ask_user`,
//! encrypts+stores answers, then on the last one builds the env and
//! `supervisor.register`s (→ `connected`, tools `mcp_{name}_{tool}`, or
//! `error`). Zero-credential servers register immediately.

use super::{
    integration_auth::{create_attached_integration, request_integration_credential},
    tool_package::callable_now,
    Args, ToolContext, ToolOut,
};
use crate::api::integrations::{CredentialStatus, McpServerKind, McpStatus};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::mcp::command_allowlist as allowlist;
use crate::mcp::{McpNamespace, McpServerSpec};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::HashMap;
use tracing::{info, warn};

/// Cap on env vars per MCP integration, so an agent can't create dozens of
/// pending callbacks. Known servers need at most 2.
const MAX_ENV_CREDENTIALS: usize = 8;

/// Tool-name prefix reserved for MCP dispatch; matches `validate_tool_name`.
const MCP_TOOL_PREFIX: &str = "mcp_";

/// Env vars the agent cannot supply — each can hijack the MCP child (`PATH`
/// lookup, `LD_LIBRARY_PATH`/`NODE_OPTIONS`/`PYTHONPATH` injection, `HOME`
/// redirect). These bypass the runuser env scrub.
const MCP_ENV_KEY_DENYLIST: &[&str] = &[
    "PATH",
    "HOME",
    "PYTHONPATH",
    "NODE_OPTIONS",
    "LD_LIBRARY_PATH",
];

/// Prefix-form denylist: catches LD_*/DYLD_*/SATURN_* families without
/// enumerating every variant.
const MCP_ENV_KEY_DENY_PREFIXES: &[&str] = &["LD_", "SATURN_", "DYLD_"];

/// Rejects env var names the agent must not supply.
pub(crate) fn validate_mcp_env_key(name: &str) -> Result<(), String> {
    if MCP_ENV_KEY_DENYLIST.contains(&name) {
        return Err(format!(
            "env var name '{}' is reserved (would override host environment at spawn time)",
            name
        ));
    }
    for prefix in MCP_ENV_KEY_DENY_PREFIXES {
        if name.starts_with(prefix) {
            return Err(format!(
                "env var name '{}' starts with reserved prefix '{}' (would defeat the MCP env scrub)",
                name, prefix
            ));
        }
    }
    Ok(())
}

/// Parses `env_credentials` into `(name, prompt)` pairs, rejecting reserved,
/// non-portable, or duplicate names.
fn parse_env_credentials(args: &Value) -> Result<Vec<(String, String)>, String> {
    let arr = match args.get("env_credentials") {
        Some(Value::Array(arr)) => arr,
        Some(_) => return Err("env_credentials must be an array".into()),
        None => return Ok(Vec::new()),
    };
    if arr.len() > MAX_ENV_CREDENTIALS {
        return Err(format!(
            "env_credentials has {} entries, max is {}",
            arr.len(),
            MAX_ENV_CREDENTIALS
        ));
    }
    let mut parsed: Vec<(String, String)> = Vec::with_capacity(arr.len());
    for (i, entry) in arr.iter().enumerate() {
        let env_name = match entry.opt_str("name") {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => return Err(format!("env_credentials[{}].name is missing or empty", i)),
        };
        validate_mcp_env_key(&env_name)
            .map_err(|msg| format!("env_credentials[{}]: {}", i, msg))?;
        super::create_watcher::validate_env_var_name(&env_name)
            .map_err(|e| format!("env_credentials[{}].name {} (got '{}')", i, e, env_name))?;
        let prompt = match entry.opt_str("prompt") {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => return Err(format!("env_credentials[{}].prompt is missing or empty", i)),
        };
        if parsed.iter().any(|(seen, _)| *seen == env_name) {
            return Err(format!(
                "env_credentials contains duplicate name '{}'",
                env_name
            ));
        }
        parsed.push((env_name, prompt));
    }
    Ok(parsed)
}

/// Paths an approval prompt may name: plain characters only, so the question
/// the user reads can't be reshaped by a crafted file name.
fn displayable_path(path: &str) -> bool {
    path.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c))
}

/// Agent-supplied arguments as one plain line; a cut says how much it hid.
fn displayable_args(args: &[String]) -> String {
    let joined: String = args
        .join(" ")
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !"*_`[]()#<>\\|".contains(*c))
        .collect();
    const CAP: usize = 1000;
    let total = joined.chars().count();
    let mut out: String = joined.chars().take(CAP).collect();
    if total > CAP {
        out.push_str(&format!("…(+{} chars)", total - CAP));
    }
    out
}

/// Lookup policy for this agent: fixed system dirs, never inside a location
/// the agent can write.
pub(crate) fn resolver(ctx: &ToolContext<'_>) -> allowlist::Resolver {
    let mut agent_writable =
        allowlist::shared_agent_writable(ctx.mcp_config.native, Some(ctx.uploads_dir));
    agent_writable.extend(
        [ctx.workspace_dir, ctx.shared_dir]
            .into_iter()
            .flatten()
            .map(std::path::Path::to_path_buf),
    );
    allowlist::Resolver::system(agent_writable)
}

/// Asks the user to approve `canonical` for the MCP command allowlist.
async fn request_command_approval(
    ctx: &ToolContext<'_>,
    canonical: &std::path::Path,
    args: &[String],
) -> ToolOut {
    let path = canonical.to_string_lossy().to_string();
    if !displayable_path(&path) {
        return Err(format!(
            "MCP command resolved to {path:?}, which is not on the MCP command allowlist and \
             cannot be offered for approval (unusual characters in its path). {}",
            allowlist::WRAPPER_HINT
        )
        .into());
    }
    let pending: Option<String> = sqlx::query_scalar(
        "SELECT id FROM callbacks WHERE sender_kind = 'agent' AND sender_id = ? \
         AND status = 'pending' AND purpose = ? AND purpose_ref = ? LIMIT 1",
    )
    .bind(ctx.agent_id)
    .bind(allowlist::PURPOSE)
    .bind(&path)
    .fetch_optional(ctx.pool)
    .await
    .unwrap_or_default();
    if let Some(existing) = pending {
        return Ok(json!({
            "status": "awaiting_command_approval",
            "callback_id": existing,
            "note": "The user was already asked to approve this binary. End your turn and \
                     retry after they answer.",
        }));
    }
    let mut question = format!(
        "Allow agents to run `{path}` as an MCP server? It is not on Saturn's MCP command \
         allowlist. Approve only a binary you recognize; approval adds it to the allowlist \
         for any arguments (Settings → Connections → MCP commands)."
    );
    if !args.is_empty() {
        question.push_str(&format!(
            " This agent's arguments, unverified: {}",
            displayable_args(args)
        ));
    }
    let options = vec!["Approve".to_string(), "Deny".to_string()];
    let callback = db::create_callback(
        ctx.pool,
        db::NewCallback {
            question: Some(&question),
            options: Some(&options),
            purpose: Some(allowlist::PURPOSE),
            purpose_ref: Some(&path),
            ..db::NewCallback::new(
                &db::MessageSender::Agent(ctx.agent_id.to_string()),
                None,
                3600,
            )
        },
    )
    .await
    .map_err(|e| format!("Failed to create approval request: {e}"))?;
    let agent_title = ctx.agent_title().await;
    events::emit(ctx.events, SystemEvent::callback_created(&callback));
    events::emit(
        ctx.events,
        SystemEvent::ask_user(ctx.agent_id, agent_title, &callback),
    );
    Ok(json!({
        "status": "awaiting_command_approval",
        "callback_id": callback.id,
        "resolved_command": path,
        "note": "This binary is not on the MCP command allowlist, so the user was asked to \
                 approve it. End your turn; if they approve, call create_mcp_integration again \
                 with the same arguments.",
    }))
}

pub fn tool() -> Tool {
    Tool::new("create_mcp_integration")
        .with_description(
            "Register a stdio MCP (Model Context Protocol) server; its tools \
             (`mcp_<name>_<tool>`) become callable through `use_tool` by your next turn. \
             **VERIFY THE PACKAGE EXISTS BEFORE CALLING.** Don't guess npm names: run \
             `npm view <pkg> name version` (E404 = fake), else `search_web` or the \
             server's GitHub README for the real run command. \
             `env_credentials` triggers one ask_user per entry; the server spawns once all \
             are answered. Never wrap the command in a shell. A binary off the allowlist \
             asks the user to approve it. Runner (npx/uvx) package args are judged by \
             auto mode, not this check. Servers reached by URL: create_remote_mcp_integration.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Short, descriptive name for this integration (alphanumeric + - + _, ≤32 chars). Used as the tool-name prefix (`mcp_<name>_<tool>`). Must be unique among your existing MCP integrations."
                },
                "command": {
                    "type": "string",
                    "description": "Executable to spawn for this MCP server, typically `npx` for Node-based servers. A bare name resolves in system bin dirs (not PATH)."
                },
                "args": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Arguments to pass to `command`. For npx servers, typically `[\"-y\", \"@modelcontextprotocol/server-slack\"]` (or the community equivalent). Defaults to empty."
                },
                "env_credentials": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Environment-variable name as the server expects it (e.g. `SLACK_BOT_TOKEN`)."
                            },
                            "prompt": {
                                "type": "string",
                                "description": "Operator-readable prompt asking the user for this credential value. Should describe where to obtain it (e.g. 'Slack bot token from app settings')."
                            }
                        },
                        "required": ["name", "prompt"]
                    },
                    "description": "Credentials the server needs as env vars at spawn time. Each element triggers a separate `ask_user` prompt; user can answer in any order. Pass `[]` for servers that need no credentials."
                }
            },
            "required": ["name", "command"],
            "additionalProperties": false
        }))
}

/// The agent-supplied MCP `name`.
pub(crate) fn mcp_name(args: &Value) -> Result<&str, String> {
    let name = args.nonempty_str("name").map_err(|e| e.0)?;
    check_mcp_name(name)?;
    Ok(name)
}

/// An MCP name is part of tool names, so at most 32 of `[A-Za-z0-9_-]`.
fn check_mcp_name(name: &str) -> Result<(), String> {
    if name.len() > 32 {
        return Err(
            "name must be 32 characters or fewer (becomes part of tool names which are capped at 64)".into(),
        );
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.is_empty() || !name.chars().all(allowed) {
        return Err(
            "name must contain only alphanumeric characters, underscores, and hyphens".into(),
        );
    }
    Ok(())
}

/// The namespaced names of `row`'s tools.
pub(super) fn tool_names(row: &db::Integration) -> Vec<String> {
    let catalog = db::mcp_tools(row);
    let named = catalog
        .iter()
        .map(|tool| format!("mcp_{}_{}", row.title, tool.name));
    named.collect()
}

/// Names of `candidate`'s tools that another MCP integration in `rows` also
/// produces; those dispatch to neither.
pub(super) fn clashing_tool_names(
    rows: &[db::Integration],
    candidate: &db::Integration,
) -> Vec<String> {
    let others = rows.iter().filter(|row| row.id != candidate.id);
    let all: Vec<_> = others.chain([candidate]).cloned().collect();
    let ambiguous = McpNamespace::of(&all).ambiguous;
    let mut clashes = tool_names(candidate);
    clashes.retain(|name| ambiguous.contains(name));
    clashes.dedup();
    clashes
}

/// A just-connected integration's callable `mcp_<name>_*` tools, plus a note
/// on how to call them and which ones another MCP integration also produces.
pub(crate) async fn connected_tools(
    ctx: &ToolContext<'_>,
    integration: &db::Integration,
    tools: &[rmcp::model::Tool],
) -> (Vec<String>, String) {
    let rows = db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
        .await
        .unwrap_or_default();
    let connected = rows.iter().find(|row| row.id == integration.id);
    let clashes = clashing_tool_names(&rows, connected.unwrap_or(integration));
    let names = tools
        .iter()
        .map(|t| format!("mcp_{}_{}", integration.title, t.name))
        .filter(|n| !clashes.contains(n))
        .collect();
    let mut note = callable_now(&format!("mcp_{}_<tool>", integration.title));
    if !clashes.is_empty() {
        note.push_str(&format!(
            " Unavailable because another MCP integration produces the same name: {}.",
            clashes.join(", ")
        ));
    }
    (names, note)
}

/// Refuses a name already used by the caller's MCP integrations or one whose
/// `mcp_<name>_` prefix would shadow an HTTP-integration tool.
pub(crate) async fn check_mcp_name_free(ctx: &ToolContext<'_>, name: &str) -> Result<(), String> {
    check_new_mcp_name(ctx.pool, ctx.agent_id, name).await
}

/// Whether an MCP integration of `agent_id` may take `name`.
pub(crate) async fn check_new_mcp_name(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    name: &str,
) -> Result<(), String> {
    check_mcp_name(name)?;
    let existing = db::get_integrations_for_agent(pool, agent_id)
        .await
        .map_err(|e| format!("DB error checking name collision: {}", e))?;
    if existing.iter().any(|e| e.kind == "mcp" && e.title == name) {
        return Err(format!(
            "You already have an MCP integration named '{}'. Names must be \
                 unique among your MCP integrations because they form the tool-name \
                 prefix (`mcp_<name>_<tool>`). Pick a different name or delete the \
                 existing one first.",
            name
        ));
    }
    let derived_prefix = format!("{}{}_", MCP_TOOL_PREFIX, name);
    let shadowed = existing
        .iter()
        .filter(|e| e.kind == "http")
        .filter_map(|e| e.config.opt_str("tool_name"))
        .find(|tn| tn.starts_with(&derived_prefix));
    match shadowed {
        Some(tn) => Err(format!(
            "MCP name '{}' would namespace-collide with your existing HTTP \
             integration tool '{}'. Pick a different name.",
            name, tn
        )),
        None => Ok(()),
    }
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let name = mcp_name(args)?;
    let command = args.nonempty_str("command")?.to_string();
    let server_args = args.str_list("args");

    let approved = allowlist::load(ctx.pool).await.unwrap_or_default();
    let verdict = allowlist::check(
        &command,
        &server_args,
        ctx.mcp_config,
        &approved,
        &resolver(ctx),
    );
    let resolved = match &verdict {
        allowlist::Verdict::Refused(msg) => return Err(msg.clone().into()),
        allowlist::Verdict::Allowed(path) | allowlist::Verdict::NeedsApproval(path) => {
            path.to_string_lossy().to_string()
        }
    };

    let env_credentials = parse_env_credentials(args)?;
    check_mcp_name_free(ctx, name).await?;
    if let allowlist::Verdict::NeedsApproval(canonical) = verdict {
        return request_command_approval(ctx, &canonical, &server_args).await;
    }

    // Zero-credential servers register immediately below; others flip to
    // connected/error once handle_callback_response resolves.
    let (initial_status, credential_status) = if env_credentials.is_empty() {
        (McpStatus::Connecting, CredentialStatus::NotApplicable)
    } else {
        (McpStatus::PendingCredentials, CredentialStatus::Missing)
    };
    let env_var_names: Vec<&str> = env_credentials.iter().map(|(n, _)| n.as_str()).collect();
    let config_str = json!({
        "kind": "mcp",
        "server_target": command,
        "server_kind": McpServerKind::Stdio,
        "available_tools": [],
        "status": initial_status,
        "credential_status": credential_status,
        // Extras the visualizer can display:
        "command": command,
        "resolved_command": resolved,
        "args": server_args,
        "env_var_names": env_var_names,
    })
    .to_string();

    let integration = create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration::by_agent("mcp", name, &config_str, ctx.agent_id),
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    .map_err(|e| format!("Failed to create integration row: {}", e))?;

    if env_credentials.is_empty() {
        let spec = McpServerSpec {
            integration_id: integration.id.clone(),
            command,
            args: server_args,
            env: HashMap::new(),
        };
        return match ctx.mcp.register(spec).await {
            Ok(tools) => {
                info!(
                    integration_id = %integration.id,
                    tool_count = tools.len(),
                    "create_mcp_integration: registered (no credentials needed)"
                );
                let (prefixed, how) = connected_tools(ctx, &integration, &tools).await;
                Ok(json!({
                    "status": "connected",
                    "integration_id": integration.id,
                    "tool_names": prefixed,
                    "note": format!(
                        "MCP integration '{}' connected, {} tool(s). {}",
                        name,
                        prefixed.len(),
                        how
                    ),
                }))
            }
            Err(e) => {
                warn!(
                    integration_id = %integration.id,
                    error = %e,
                    "create_mcp_integration: register failed"
                );
                Err(format!(
                    "Integration row was created but the MCP server failed to start: {}. \
                     Most common causes, in rough order of frequency: (1) the npm package \
                     doesn't exist — verify with `npm view <package-name>` before retrying; (2) \
                     the package exists but the binary entry point is different from what \
                     `npx -y <package>` invokes — check the package's README; (3) wrong \
                     command/args; (4) the server requires env vars you didn't list in \
                     `env_credentials`. Delete this integration and recreate with corrected args.",
                    e
                )
                .into())
            }
        };
    }

    let agent_title = ctx.agent_title().await;
    let mut pending: Vec<Value> = Vec::with_capacity(env_credentials.len());
    for (env_name, user_prompt) in &env_credentials {
        let question = format!(
            "Agent '{}' wants to register MCP integration '{}'. Provide the value for \
             environment variable `{}`: {}",
            agent_title, name, env_name, user_prompt
        );
        let callback_id = request_integration_credential(
            ctx.pool,
            ctx.events,
            ctx.agent_id,
            &agent_title,
            &integration.id,
            db::CredentialPurpose::Mcp,
            question,
        )
        .await
        .map_err(|e| {
            format!(
                "Failed to create callback for credential '{}': {}",
                env_name, e
            )
        })?;
        pending.push(json!({
            "callback_id": callback_id,
            "env_var": env_name,
        }));
    }

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        pending_count = pending.len(),
        "create_mcp_integration: registered, awaiting credentials"
    );

    Ok(json!({
        "status": McpStatus::PendingCredentials,
        "integration_id": integration.id,
        "pending_credentials": pending,
        "note": format!(
            "MCP integration '{}' created. {} credential prompt(s) sent to the user via \
             ask_user. End your turn — when the LAST credential is answered, Saturn spawns \
             the server, handshakes, and the tools (`mcp_{}_<tool>`) are announced to you \
             next turn.",
            name, pending.len(), name
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    async fn attached(
        rig: &Rig,
        agent: &str,
        kind: &str,
        title: &str,
        config: Value,
    ) -> db::Integration {
        let config = config.to_string();
        let new = db::NewAttachedIntegration::by_agent(kind, title, &config, agent);
        db::create_attached_integration(&rig.pool, &new)
            .await
            .unwrap()
    }

    /// An attached MCP integration connected to an in-process server offering
    /// `tools`.
    async fn connected(
        rig: &Rig,
        agent: &str,
        title: &str,
        tools: &[&str],
    ) -> (db::Integration, Vec<rmcp::model::Tool>) {
        let row = attached(rig, agent, "mcp", title, json!({})).await;
        let tools = connect(rig, &row.id, tools).await.unwrap();
        (row, tools)
    }

    /// Has the integration `id` connect to an in-process server offering `tools`.
    async fn connect(
        rig: &Rig,
        id: &str,
        tools: &[&str],
    ) -> Result<Vec<rmcp::model::Tool>, crate::mcp::McpError> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let catalog: Vec<Value> = tools
            .iter()
            .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
            .collect();
        let (server, client) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["method"].as_str() {
                    Some("initialize") => json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fake", "version": "0"},
                    }),
                    Some("tools/list") => json!({"tools": catalog}),
                    _ => continue,
                };
                let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let spec = McpServerSpec {
            integration_id: id.into(),
            command: "in-process".into(),
            args: Vec::new(),
            env: HashMap::new(),
        };
        rig.mcp.register_with_transport(spec, client).await
    }

    #[tokio::test]
    async fn a_server_whose_tools_could_not_be_stored_is_not_connected() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let rig = Rig::new(&pool);
        let row = attached(&rig, &caller.id, "mcp", "notes", json!({})).await;
        sqlx::raw_sql(
            "CREATE TRIGGER fail BEFORE UPDATE ON integrations
             WHEN json_extract(NEW.config, '$.tool_definitions') IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'fixture'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let status = || async {
            let row = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
            (row.config["status"].clone(), db::mcp_tools(&row).len())
        };
        assert!(connect(&rig, &row.id, &["list"]).await.is_err());
        assert_eq!(rig.mcp.registered_count().await, 0);
        assert_eq!(status().await, (json!("error"), 0));

        sqlx::raw_sql("DROP TRIGGER fail")
            .execute(&pool)
            .await
            .unwrap();
        connect(&rig, &row.id, &["list"]).await.unwrap();
        assert_eq!(status().await, (json!("connected"), 1));
    }

    #[tokio::test]
    async fn tools_two_mcp_integrations_both_produce_are_withheld() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let rig = Rig::new(&pool);
        let (first, tools) = connected(&rig, &caller.id, "a_b", &["c"]).await;
        let ctx = rig.ctx(&caller.id);
        assert_eq!(
            connected_tools(&ctx, &first, &tools).await,
            (
                vec!["mcp_a_b_c".to_string()],
                callable_now("mcp_a_b_<tool>")
            )
        );
        let (second, tools) = connected(&rig, &caller.id, "a", &["b_c", "d"]).await;
        assert_eq!(
            connected_tools(&ctx, &second, &tools).await,
            (
                vec!["mcp_a_d".to_string()],
                callable_now("mcp_a_<tool>")
                    + " Unavailable because another MCP integration produces the same name: \
                       mcp_a_b_c."
            )
        );

        let other = agent(&pool, "Other").await;
        db::create_agent_integration(&pool, &other.id, &first.id)
            .await
            .unwrap();
        let args = json!({"integration_id": second.id});
        let refused = rig.run(&other.id, "attach_integration", &args).await;
        assert_eq!(
            refused.unwrap_err().0,
            "Attaching 'a' would give two MCP integrations the same tool name (mcp_a_b_c). \
             Detach the other integration first."
        );
    }

    #[tokio::test]
    async fn mcp_names_taken_by_the_callers_integrations_are_refused() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let rig = Rig::new(&pool);
        attached(&rig, &caller.id, "mcp", "slack", json!({})).await;
        let http = json!({"tool_name": "mcp_jira_search"});
        attached(&rig, &caller.id, "http", "Jira", http).await;
        let ctx = rig.ctx(&caller.id);
        for (name, expected) in [
            ("slack", "You already have an MCP integration named 'slack'."),
            ("jira", "MCP name 'jira' would namespace-collide with your existing HTTP integration tool 'mcp_jira_search'."),
        ] {
            let refused = check_mcp_name_free(&ctx, name).await.unwrap_err();
            assert!(refused.starts_with(expected), "{refused}");
        }
        assert_eq!(check_mcp_name_free(&ctx, "Jira").await, Ok(()));

        let other = agent(&pool, "Other").await;
        let twin = attached(&rig, &other.id, "mcp", "slack", json!({})).await;
        let args = json!({"integration_id": twin.id});
        let refused = rig
            .run(&caller.id, "attach_integration", &args)
            .await
            .unwrap_err();
        let expected = "You already have an MCP integration named 'slack' attached.";
        assert!(refused.0.starts_with(expected), "{}", refused.0);
    }

    fn validate_mcp_command(command: &str, list: &[&str]) -> Result<(), String> {
        let config = crate::config::McpConfig {
            command_allowlist: list.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        let resolver = allowlist::Resolver::system(Vec::new());
        match allowlist::check(command, &[], &config, &[], &resolver) {
            allowlist::Verdict::Allowed(_) => Ok(()),
            allowlist::Verdict::Refused(msg) => Err(msg),
            allowlist::Verdict::NeedsApproval(_) => {
                Err("not in the configured allowlist; needs approval".into())
            }
        }
    }

    #[test]
    fn long_prompt_args_say_how_much_was_cut() {
        let shown = displayable_args(&["a".repeat(1500)]);
        assert!(shown.ends_with("…(+500 chars)"), "{shown}");
        assert_eq!(displayable_args(&["-y".into(), "pkg".into()]), "-y pkg");
    }

    #[test]
    fn env_credentials_use_the_watcher_name_rule() {
        let parse = |name: &str| {
            parse_env_credentials(&json!({"env_credentials": [{"name": name, "prompt": "p"}]}))
        };
        assert_eq!(
            parse("TG_TOKEN").unwrap(),
            vec![("TG_TOKEN".into(), "p".into())]
        );
        assert!(parse("1TOKEN").unwrap_err().contains("start with a letter"));
        assert!(parse(&"X".repeat(65))
            .unwrap_err()
            .contains("64 characters"));
        assert!(parse("NODE_OPTIONS").unwrap_err().contains("reserved"));
    }

    #[test]
    fn mcp_env_keys_refuse_reserved_names_and_prefixes() {
        for (key, expected) in [
            ("PATH", "reserved"),
            ("HOME", "reserved"),
            ("PYTHONPATH", "reserved"),
            ("NODE_OPTIONS", "reserved"),
            ("LD_LIBRARY_PATH", "LD_"),
            ("LD_PRELOAD", "LD_"),
            ("DYLD_INSERT_LIBRARIES", "DYLD_"),
            ("SATURN_CREDENTIALS__KEY", "SATURN_"),
        ] {
            let err = validate_mcp_env_key(key).unwrap_err();
            assert!(err.contains(expected), "{key}: {err}");
        }
        for key in [
            "BOT_TOKEN",
            "API_KEY",
            "SLACK_TEAM_ID",
            "GITHUB_PERSONAL_ACCESS_TOKEN",
            "NOTION_API_KEY",
        ] {
            assert_eq!(validate_mcp_env_key(key), Ok(()), "{key}");
        }
    }

    #[test]
    fn mcp_commands_resolve_against_the_allowlist() {
        let echo_only = ["/usr/bin/echo"];
        let missing = validate_mcp_command("definitely-not-a-real-binary-xyz-123", &echo_only);
        assert!(missing.unwrap_err().contains("not found"));
        if std::fs::canonicalize("/bin/sh").is_ok() {
            let err = validate_mcp_command("/bin/sh", &echo_only).unwrap_err();
            assert!(
                err.contains("never allowed") && err.contains("create_remote_mcp_integration"),
                "error should name the violation; got: {err}"
            );
        }
        // /usr/bin/echo stands in for npx (only present in the Docker image).
        let Ok(echo) = std::fs::canonicalize("/usr/bin/echo") else {
            eprintln!("skipping: /usr/bin/echo not present on this host");
            return;
        };
        validate_mcp_command("/usr/bin/echo", &echo_only).expect("absolute allowlisted path");
        validate_mcp_command("echo", &echo_only).expect("should resolve via PATH");
        // Not-installed allowlist entries are skipped, not fatal.
        validate_mcp_command(
            "/usr/bin/echo",
            &["/nonexistent/path/to/something", "/usr/bin/echo"],
        )
        .expect("should match the second entry");
        // Empty allowlist = closed canvas.
        let err = validate_mcp_command("/usr/bin/echo", &[]).unwrap_err();
        assert!(err.contains("not in the configured allowlist"));
        let dir = tempfile::tempdir().unwrap();
        let runner = dir.path().join("runner");
        std::os::unix::fs::symlink(&echo, &runner).unwrap();
        let err = validate_mcp_command(runner.to_str().unwrap(), &echo_only).unwrap_err();
        assert!(err.contains("root-owned"), "{err}");
    }

    #[test]
    fn mcp_config_default_seeds_npx_and_uvx() {
        let allowlist = crate::config::McpConfig::default().command_allowlist;
        for seeded in ["/usr/bin/npx", "/usr/local/bin/uvx"] {
            assert!(
                allowlist.iter().any(|path| path == seeded),
                "default allowlist must seed {seeded}; got: {allowlist:?}"
            );
        }
    }
}
