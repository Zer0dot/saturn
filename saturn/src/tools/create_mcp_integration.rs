//! `create_mcp_integration` agent tool — registers an MCP server. Agent
//! supplies `name`/`command`/`env_credentials`; Saturn persists the row,
//! collects each credential via an `mcp_credential` callback + `ask_user`,
//! encrypts+stores answers, then on the last one builds the env and
//! `supervisor.register`s (→ `connected`, tools `mcp_{name}_{tool}`, or
//! `error`). Zero-credential servers register immediately.

use super::{ToolContext, ToolResult};
use crate::api::integrations::{CredentialStatus, McpServerKind, McpStatus};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::mcp::McpServerSpec;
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
/// redirect). These bypass the runuser env scrub; catalog installs skip this.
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

/// Verifies the agent-supplied command canonicalizes to an allowlist entry:
/// resolves relative commands via `PATH`, follows symlinks;
/// empty allowlist blocks everything.
pub(crate) fn validate_mcp_command(command: &str, allowlist: &[String]) -> Result<(), String> {
    let candidate = resolve_to_canonical(command).ok_or_else(|| {
        format!(
            "MCP command '{}' not found or not a regular file. Use an absolute path or a binary on PATH that resolves to one of the allowlisted entries: {:?}",
            command, allowlist
        )
    })?;

    for entry in allowlist {
        if let Ok(canon) = std::fs::canonicalize(entry) {
            if canon == candidate {
                return Ok(());
            }
        }
        // Entry not installed on this host — skip and keep looking.
    }

    Err(format!(
        "MCP command '{}' (resolved to {:?}) is not in the configured allowlist {:?}. \
         Use `install_common_integration` for catalog entries, or ask the operator to \
         add this binary to `[mcp] command_allowlist` in saturn.toml.",
        command, candidate, allowlist
    ))
}

/// Resolves a command name to its canonical absolute path: canonicalizes
/// directly if absolute, else walks `PATH`. `None` if nothing is found.
fn resolve_to_canonical(command: &str) -> Option<std::path::PathBuf> {
    let p = std::path::PathBuf::from(command);
    if p.is_absolute() {
        return std::fs::canonicalize(&p).ok();
    }
    let path_var = std::env::var("PATH").ok()?;
    for dir in path_var.split(':') {
        let candidate = std::path::PathBuf::from(dir).join(command);
        if candidate.is_file() {
            return std::fs::canonicalize(&candidate).ok();
        }
    }
    None
}

pub fn tool() -> Tool {
    Tool::new("create_mcp_integration")
        .with_description(
            "Register an MCP (Model Context Protocol) server; its tools become callable next \
             turn prefixed `mcp_<name>_`. Common servers + typical env vars: Telegram \
             (`TELEGRAM_BOT_TOKEN`), Slack (`SLACK_BOT_TOKEN`, `SLACK_TEAM_ID`), GitHub-MCP \
             (`GITHUB_PERSONAL_ACCESS_TOKEN`), Notion (`NOTION_API_KEY`). \
             \
             **VERIFY THE PACKAGE EXISTS BEFORE CALLING.** Don't guess npm names — many \
             obvious ones don't exist. Steps: (1) `bash` `npm view <pkg> name version` — \
             exits 0 if real, non-zero `E404` if not. (2) If unknown, `search_web` for \
             `<service> MCP server site:npmjs.com` or `site:github.com`. (3) Many MCP \
             servers aren't on npm — check the GitHub README for the actual install/run \
             command. \
             \
             `env_credentials` triggers one ask_user per entry; server spawns once all \
             are answered. On handshake or credential error, `status` flips to `error` — \
             recall with corrected values.",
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
                    "description": "Executable to spawn for this MCP server, typically `npx` for Node-based servers. Saturn resolves it via PATH."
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return ToolResult::Error("Missing or empty 'name'".into()),
    };
    if name.len() > 32 {
        return ToolResult::Error(
            "name must be 32 characters or fewer (becomes part of tool names which are capped at 64)".into(),
        );
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        return ToolResult::Error(
            "name must contain only alphanumeric characters, underscores, and hyphens".into(),
        );
    }

    let command = match args.get("command").and_then(|v| v.as_str()) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => return ToolResult::Error("Missing or empty 'command'".into()),
    };
    let server_args: Vec<String> = args
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // Catalog installs skip this check (they call db::create_integration directly).
    if let Err(msg) = validate_mcp_command(&command, &ctx.mcp_config.command_allowlist) {
        return ToolResult::Error(msg);
    }

    let env_credentials: Vec<(String, String)> = match args.get("env_credentials") {
        Some(Value::Array(arr)) => {
            if arr.len() > MAX_ENV_CREDENTIALS {
                return ToolResult::Error(format!(
                    "env_credentials has {} entries, max is {}",
                    arr.len(),
                    MAX_ENV_CREDENTIALS
                ));
            }
            let mut parsed = Vec::with_capacity(arr.len());
            for (i, entry) in arr.iter().enumerate() {
                let env_name = match entry.get("name").and_then(|v| v.as_str()) {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => {
                        return ToolResult::Error(format!(
                            "env_credentials[{}].name is missing or empty",
                            i
                        ))
                    }
                };
                // Loose POSIX-ish check; a typo only breaks the server's auth, not Saturn.
                if !env_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return ToolResult::Error(format!(
                        "env_credentials[{}].name must be alphanumeric + underscore (got '{}')",
                        i, env_name
                    ));
                }
                // Reject names that would override host-critical env vars.
                if let Err(msg) = validate_mcp_env_key(&env_name) {
                    return ToolResult::Error(format!("env_credentials[{}]: {}", i, msg));
                }
                let prompt = match entry.get("prompt").and_then(|v| v.as_str()) {
                    Some(p) if !p.is_empty() => p.to_string(),
                    _ => {
                        return ToolResult::Error(format!(
                            "env_credentials[{}].prompt is missing or empty",
                            i
                        ))
                    }
                };
                parsed.push((env_name, prompt));
            }
            parsed
        }
        Some(_) => return ToolResult::Error("env_credentials must be an array".into()),
        None => Vec::new(),
    };

    // Reject duplicate env_var names (would overwrite earlier credentials).
    let mut seen = std::collections::HashSet::new();
    for (env_name, _) in &env_credentials {
        if !seen.insert(env_name.as_str()) {
            return ToolResult::Error(format!(
                "env_credentials contains duplicate name '{}'",
                env_name
            ));
        }
    }

    // Name collision check, per-agent, kind='mcp' only.
    let existing = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(rows) => rows,
        Err(e) => return ToolResult::Error(format!("DB error checking name collision: {}", e)),
    };
    for existing_int in &existing {
        if existing_int.kind == "mcp" && existing_int.title == name {
            return ToolResult::Error(format!(
                "You already have an MCP integration named '{}'. Names must be \
                 unique among your MCP integrations because they form the tool-name \
                 prefix (`mcp_<name>_<tool>`). Pick a different name or delete the \
                 existing one first.",
                name
            ));
        }
    }

    // Guard against a derived `mcp_<name>_` prefix colliding with an existing
    // HTTP-integration tool name (mirrors validate_tool_name's mcp_* reservation).
    let derived_prefix = format!("{}{}_", MCP_TOOL_PREFIX, name);
    for existing_int in &existing {
        if existing_int.kind == "http" {
            if let Some(tn) = existing_int
                .config
                .get("tool_name")
                .and_then(|v| v.as_str())
            {
                if tn.starts_with(&derived_prefix) {
                    return ToolResult::Error(format!(
                        "MCP name '{}' would namespace-collide with your existing HTTP \
                         integration tool '{}'. Pick a different name.",
                        name, tn
                    ));
                }
            }
        }
    }

    let server_kind = McpServerKind::Stdio;
    let initial_status = if env_credentials.is_empty() {
        // Zero-credential path registers immediately below.
        McpStatus::Connecting
    } else {
        // Flips to connected/error once handle_callback_response resolves.
        McpStatus::PendingCredentials
    };
    let credential_status = if env_credentials.is_empty() {
        CredentialStatus::NotApplicable
    } else {
        CredentialStatus::Missing
    };

    let env_var_names: Vec<&str> = env_credentials.iter().map(|(n, _)| n.as_str()).collect();
    let config = json!({
        "kind": "mcp",
        "server_target": command,
        "server_kind": server_kind,
        "available_tools": [],
        "status": initial_status,
        "credential_status": credential_status,
        // Extras the visualizer can display:
        "command": command,
        "args": server_args.clone(),
        "env_var_names": env_var_names,
    });
    let config_str = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    let integration = match db::create_integration(
        ctx.pool,
        "mcp",
        "mcp",
        name,
        &config_str,
        true, // discoverable
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create integration row: {}", e)),
    };

    if let Err(e) = db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id).await {
        return ToolResult::Error(format!(
            "Integration row created but failed to attach to agent: {}",
            e
        ));
    }

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "mcp".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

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
                let prefixed: Vec<String> = tools
                    .iter()
                    .map(|t| format!("mcp_{}_{}", name, t.name))
                    .collect();
                ToolResult::Success(json!({
                    "status": "connected",
                    "integration_id": integration.id,
                    "tool_names": prefixed,
                    "note": format!(
                        "MCP integration '{}' connected. {} tool(s) available immediately — \
                         you can call `mcp_{}_<tool>` in this same turn.",
                        name,
                        prefixed.len(),
                        name
                    ),
                }))
            }
            Err(e) => {
                warn!(
                    integration_id = %integration.id,
                    error = %e,
                    "create_mcp_integration: register failed"
                );
                ToolResult::Error(format!(
                    "Integration row was created but the MCP server failed to start: {}. \
                     Most common causes, in rough order of frequency: (1) the npm package \
                     doesn't exist — verify with `npm view <package-name>` before retrying; (2) \
                     the package exists but the binary entry point is different from what \
                     `npx -y <package>` invokes — check the package's README; (3) wrong \
                     command/args; (4) the server requires env vars you didn't list in \
                     `env_credentials`. Delete this integration and recreate with corrected args.",
                    e
                ))
            }
        };
    }

    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };
    let mut pending: Vec<Value> = Vec::with_capacity(env_credentials.len());
    for (env_name, user_prompt) in &env_credentials {
        let question = format!(
            "Agent '{}' wants to register MCP integration '{}'. Provide the value for \
             environment variable `{}`: {}",
            agent_title, name, env_name, user_prompt
        );
        let cb = match db::create_callback(
            ctx.pool,
            &db::MessageSender::Agent(ctx.agent_id.to_string()),
            None, // user-facing
            3600, // 1h before first ping
            None, // any user can answer
            Some(&question),
            None, // free-form
            None,
            Some(db::CredentialPurpose::Mcp.as_str()),
            Some(&integration.id),
        )
        .await
        {
            Ok(cb) => cb,
            Err(e) => {
                return ToolResult::Error(format!(
                    "Failed to create callback for credential '{}': {}",
                    env_name, e
                ))
            }
        };
        events::emit(
            ctx.events,
            SystemEvent::CallbackCreated {
                id: cb.id.clone(),
                from: ctx.agent_id.to_string(),
                to: "user".to_string(),
            },
        );
        events::emit(
            ctx.events,
            SystemEvent::AgentAskUser {
                agent_id: ctx.agent_id.to_string(),
                agent_title: agent_title.clone(),
                callback_id: cb.id.clone(),
                question: question.clone(),
                options: vec![],
                sub_questions: Vec::new(),
                target_user: None,
                purpose: Some(db::CredentialPurpose::Mcp.as_str().to_string()),
            },
        );
        pending.push(json!({
            "callback_id": cb.id,
            "env_var": env_name,
        }));
    }

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        pending_count = pending.len(),
        "create_mcp_integration: registered, awaiting credentials"
    );

    ToolResult::Success(json!({
        "status": McpStatus::PendingCredentials,
        "integration_id": integration.id,
        "pending_credentials": pending,
        "note": format!(
            "MCP integration '{}' created. {} credential prompt(s) sent to the user via \
             ask_user. End your turn — when the LAST credential is answered, Saturn spawns \
             the server, handshakes, and the tools become available next turn (prefixed \
             `mcp_{}_`).",
            name, pending.len(), name
        ),
    }))
}

// non_snake_case: test names embed the env var under test (PATH, LD_*, …).
#[cfg(test)]
#[allow(non_snake_case)]
mod tests {
    use super::*;

    #[test]
    fn validate_mcp_env_key_rejects_PATH() {
        let err = validate_mcp_env_key("PATH").unwrap_err();
        assert!(err.contains("reserved"));
    }

    #[test]
    fn validate_mcp_env_key_rejects_HOME() {
        assert!(validate_mcp_env_key("HOME").is_err());
    }

    #[test]
    fn validate_mcp_env_key_rejects_PYTHONPATH() {
        assert!(validate_mcp_env_key("PYTHONPATH").is_err());
    }

    #[test]
    fn validate_mcp_env_key_rejects_NODE_OPTIONS() {
        assert!(validate_mcp_env_key("NODE_OPTIONS").is_err());
    }

    #[test]
    fn validate_mcp_env_key_rejects_LD_LIBRARY_PATH_via_prefix() {
        let err = validate_mcp_env_key("LD_LIBRARY_PATH").unwrap_err();
        assert!(
            err.contains("LD_"),
            "error should name the LD_ prefix; got: {}",
            err
        );
    }

    #[test]
    fn validate_mcp_env_key_rejects_LD_PRELOAD_via_prefix() {
        assert!(validate_mcp_env_key("LD_PRELOAD").is_err());
    }

    #[test]
    fn validate_mcp_env_key_rejects_DYLD_INSERT_LIBRARIES_via_prefix() {
        let err = validate_mcp_env_key("DYLD_INSERT_LIBRARIES").unwrap_err();
        assert!(err.contains("DYLD_"));
    }

    #[test]
    fn validate_mcp_env_key_rejects_SATURN_prefix() {
        let err = validate_mcp_env_key("SATURN_CREDENTIALS__KEY").unwrap_err();
        assert!(err.contains("SATURN_"));
    }

    #[test]
    fn validate_mcp_env_key_accepts_normal_token_keys() {
        for k in [
            "BOT_TOKEN",
            "API_KEY",
            "SLACK_TEAM_ID",
            "GITHUB_PERSONAL_ACCESS_TOKEN",
            "NOTION_API_KEY",
        ] {
            assert!(
                validate_mcp_env_key(k).is_ok(),
                "expected {} to pass; got: {:?}",
                k,
                validate_mcp_env_key(k)
            );
        }
    }

    #[test]
    fn validate_mcp_command_accepts_absolute_allowlisted_path() {
        // /usr/bin/echo stands in for npx (only present in the Docker image).
        let allowlist = vec!["/usr/bin/echo".to_string()];
        if std::fs::canonicalize("/usr/bin/echo").is_err() {
            eprintln!("skipping: /usr/bin/echo not present on this host");
            return;
        }
        validate_mcp_command("/usr/bin/echo", &allowlist).expect("should accept");
    }

    #[test]
    fn validate_mcp_command_rejects_absolute_non_allowlisted_path() {
        let allowlist = vec!["/usr/bin/echo".to_string()];
        if std::fs::canonicalize("/bin/sh").is_err() {
            eprintln!("skipping: /bin/sh not present on this host");
            return;
        }
        let err = validate_mcp_command("/bin/sh", &allowlist).unwrap_err();
        assert!(
            err.contains("not in the configured allowlist"),
            "error should name the violation; got: {}",
            err
        );
    }

    #[test]
    fn validate_mcp_command_resolves_relative_via_PATH() {
        if std::fs::canonicalize("/usr/bin/echo").is_err() {
            eprintln!("skipping: /usr/bin/echo not present on this host");
            return;
        }
        let allowlist = vec!["/usr/bin/echo".to_string()];
        validate_mcp_command("echo", &allowlist).expect("should resolve via PATH");
    }

    #[test]
    fn validate_mcp_command_rejects_relative_not_in_PATH() {
        let allowlist = vec!["/usr/bin/echo".to_string()];
        let err =
            validate_mcp_command("definitely-not-a-real-binary-xyz-123", &allowlist).unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn validate_mcp_command_rejects_with_empty_allowlist() {
        // Empty allowlist = closed canvas; catalog installs skip this validator.
        if std::fs::canonicalize("/usr/bin/echo").is_err() {
            eprintln!("skipping: /usr/bin/echo not present on this host");
            return;
        }
        let err = validate_mcp_command("/usr/bin/echo", &[]).unwrap_err();
        assert!(err.contains("not in the configured allowlist"));
    }

    #[test]
    fn validate_mcp_command_skips_allowlist_entries_that_dont_exist() {
        // Not-installed allowlist entries are skipped, not fatal.
        if std::fs::canonicalize("/usr/bin/echo").is_err() {
            eprintln!("skipping: /usr/bin/echo not present on this host");
            return;
        }
        let allowlist = vec![
            "/nonexistent/path/to/something".to_string(),
            "/usr/bin/echo".to_string(),
        ];
        validate_mcp_command("/usr/bin/echo", &allowlist).expect("should match the second entry");
    }

    #[test]
    fn mcp_config_default_seeds_npx_and_uvx() {
        let default = crate::config::McpConfig::default();
        assert!(
            default
                .command_allowlist
                .contains(&"/usr/bin/npx".to_string()),
            "default allowlist must seed npx; got: {:?}",
            default.command_allowlist
        );
        assert!(
            default
                .command_allowlist
                .contains(&"/usr/local/bin/uvx".to_string()),
            "default allowlist must seed uvx; got: {:?}",
            default.command_allowlist
        );
    }
}
