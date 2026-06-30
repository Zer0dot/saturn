//! `create_mcp_integration` agent tool.
//!
//! Lets an agent register an MCP server (Telegram, Slack, GitHub-MCP, etc.).
//! Flow:
//!
//! 1. Agent calls the tool with `name`, `command`, optional `args`, and
//!    `env_credentials: [{name, prompt}]`.
//! 2. Saturn persists the integration row (`kind='mcp'`, status `pending_credentials`
//!    when N > 0 / `connecting` when N == 0).
//! 3. For each entry in `env_credentials`, Saturn opens a callback with
//!    `purpose='mcp_credential'` and emits `agent.ask_user` SSE.
//! 4. User answers each callback (UI: a list of pending prompts). Each answer:
//!    encrypts + stores the value as a `credentials` row with deterministic
//!    name `mcp:{integration_id}:{env_var}`. The agent's history shows
//!    `Answer: [credential supplied; Saturn will inject at server-spawn time]`.
//! 5. When the *last* `mcp_credential` callback fulfills,
//!    `handle_callback_response` decrypts all stored credentials, builds the
//!    server's env, and calls `supervisor.register(spec)`. On success the
//!    integration's status flips to `connected` and its tool catalog becomes
//!    available next turn (namespaced as `mcp_{name}_{tool}`); on failure
//!    `error` with `last_error`.
//!
//! For zero-credential servers the tool registers immediately (no callback
//! flow). For the agent's UX, the response always tells them whether to end
//! the turn (pending) or whether tools are ready (connected).

use super::{ToolContext, ToolResult};
use crate::api::integrations::{CredentialStatus, McpServerKind, McpStatus};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::mcp::McpServerSpec;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::HashMap;
use tracing::{info, warn};

/// Hard cap on how many env vars one MCP integration can collect. Prevents an
/// agent from creating an integration with 50 callbacks pending. Server
/// catalogs we care about (Slack: 2, Telegram: 1, GitHub-MCP: 1, Notion: 1)
/// fit comfortably under 8.
const MAX_ENV_CREDENTIALS: usize = 8;

/// Reserved tool-name prefix that flags a tool dispatch as MCP. Matches the
/// reservation in `validate_tool_name`. Centralized here so a future rename
/// touches one constant.
const MCP_TOOL_PREFIX: &str = "mcp_";

/// Env var names that the agent cannot supply via `env_credentials`. Each of
/// these can override the host's process environment in ways that hijack the
/// MCP child or its tooling (`PATH` redirects binary lookup, `LD_LIBRARY_PATH`
/// preloads shared libraries via search paths, `NODE_OPTIONS` injects Node CLI
/// flags including `--require ./evil.js`, `PYTHONPATH` hijacks Python module
/// resolution, `HOME` redirects per-user config files).
///
/// Per-integration env keys land in the runuser `--whitelist-environment`
/// CSV at spawn time (`src/mcp.rs:160-166`), defeating the `SAFE_ENV_FORWARD_MCP`
/// scrub for any key the agent supplies. This denylist gates the agent-direct
/// path. Catalog installs use `db::create_integration` directly and bypass.
const MCP_ENV_KEY_DENYLIST: &[&str] = &[
    "PATH",
    "HOME",
    "PYTHONPATH",
    "NODE_OPTIONS",
    "LD_LIBRARY_PATH",
];

/// Prefix-form denylist. Catches the LD_* / DYLD_* / SATURN_* families without
/// having to enumerate every variant (`LD_PRELOAD`, `LD_AUDIT`, `DYLD_INSERT_LIBRARIES`, …).
const MCP_ENV_KEY_DENY_PREFIXES: &[&str] = &["LD_", "SATURN_", "DYLD_"];

/// Reject env var names the agent must not supply. Called from the existing
/// `env_credentials[i].name` validation loop in `exec`.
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

/// Verify the agent-supplied MCP command canonicalizes to a configured allowlist
/// entry. Resolves relative commands via `PATH` (matches OS-level resolution),
/// then `canonicalize` to follow symlinks before comparing realpaths. Empty
/// allowlist blocks everything (operators can lock the canvas to catalog-only).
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
        // Allowlist entry not on this host (operator config for a binary
        // that isn't installed). Skip silently and keep looking.
    }

    Err(format!(
        "MCP command '{}' (resolved to {:?}) is not in the configured allowlist {:?}. \
         Use `install_common_integration` for catalog entries, or ask the operator to \
         add this binary to `[mcp] command_allowlist` in saturn.toml.",
        command, candidate, allowlist
    ))
}

/// Resolve a command name to its canonical absolute path. Absolute path:
/// canonicalize directly. Relative: walk `PATH` looking for the first existing
/// file. Returns `None` if neither finds an existing regular file.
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
    // -- Argument extraction & validation --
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

    // Command allowlist: resolve to canonical realpath, must match a
    // canonicalized allowlist entry. Catalog installs bypass this check by
    // going through `install_common_integration → db::create_integration`
    // directly — see install_common_integration.rs.
    if let Err(msg) = validate_mcp_command(&command, &ctx.mcp_config.command_allowlist) {
        return ToolResult::Error(msg);
    }

    // env_credentials parsing. Default to empty array. Validate each element.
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
                // Env-var names per POSIX: alphanumeric + underscore, no leading digit.
                // Loose check — most servers follow this, and a typo would only
                // break the server's auth, not Saturn itself.
                if !env_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return ToolResult::Error(format!(
                        "env_credentials[{}].name must be alphanumeric + underscore (got '{}')",
                        i, env_name
                    ));
                }
                // Denylist: reject env names that would override host environment
                // variables the MCP child relies on for safe execution
                // (`PATH`, `LD_*`, `SATURN_*`, etc.). See MCP_ENV_KEY_DENYLIST docs.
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

    // Reject duplicate env_var names within the request — would silently
    // overwrite earlier credentials when stored under the same key.
    let mut seen = std::collections::HashSet::new();
    for (env_name, _) in &env_credentials {
        if !seen.insert(env_name.as_str()) {
            return ToolResult::Error(format!(
                "env_credentials contains duplicate name '{}'",
                env_name
            ));
        }
    }

    // -- Name collision check (per-agent, kind='mcp' only) --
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

    // -- Reject the reserved prefix collision: an agent shouldn't be able to
    // pick a name that, when combined with a server-side tool name, would
    // produce an `mcp_*` namespace dispatchable by the supervisor without
    // actually being routed there. The validate_tool_name reservation already
    // blocks `mcp_*` for HTTP integrations; this is the corresponding guard
    // on the MCP side. (Practically: don't let agents name an MCP integration
    // such that their HTTP integration's existing tool would collide.)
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

    // -- Build & persist the integration row --
    let server_kind = McpServerKind::Stdio;
    let initial_status = if env_credentials.is_empty() {
        // Zero-credential servers register immediately below; status reflects
        // the in-flight handshake.
        McpStatus::Connecting
    } else {
        // Flips to `connecting` (then `connected` | `error`) inside
        // `handle_callback_response` once the last credential lands.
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

    // -- Zero-credential path: register synchronously --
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

    // -- N-credential path: open one callback per env var --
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

// Test names allow non-snake-case env var names (PATH, LD_*, SATURN_*) for
// readability — the env var itself is what's being tested, and casing
// matches the actual environment-variable convention.
#[cfg(test)]
#[allow(non_snake_case)]
mod tests {
    use super::*;

    // ---- env-key denylist ----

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

    // ---- command allowlist ----

    #[test]
    fn validate_mcp_command_accepts_absolute_allowlisted_path() {
        // /usr/bin/echo is the most universally-present binary on dev / CI
        // hosts. Stand-in for npx (which only lives on the Docker image).
        let allowlist = vec!["/usr/bin/echo".to_string()];
        // Skip if /usr/bin/echo doesn't exist on this host (rare but possible).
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
        // command="echo" with /usr/bin/echo on allowlist. PATH lookup walks
        // and finds /usr/bin/echo (or whatever path echo lives on).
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
        // Closed-canvas mode: empty allowlist blocks everything from the
        // agent-direct path. Catalog still works because it doesn't call
        // through this validator.
        if std::fs::canonicalize("/usr/bin/echo").is_err() {
            eprintln!("skipping: /usr/bin/echo not present on this host");
            return;
        }
        let err = validate_mcp_command("/usr/bin/echo", &[]).unwrap_err();
        assert!(err.contains("not in the configured allowlist"));
    }

    #[test]
    fn validate_mcp_command_skips_allowlist_entries_that_dont_exist() {
        // Allowlist contains a path that doesn't exist on this host
        // (operator-configured for a binary not yet installed). Should
        // silently skip and continue checking other entries.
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
