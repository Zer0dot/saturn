//! bash tool — execute shell commands for exploration.
//!
//! Sandbox + spawn + timeout lives in `super::oneshot`; this module is
//! the agent-facing wrapper that adds: arg parsing, working-dir validation
//! against `ProtectedPaths`, GitHub env injection, lossy-decode +
//! macOS-warning filter + 50K stdout truncation, and the `ToolResult`
//! envelope.

use super::oneshot::{run_oneshot, OneshotError, OneshotOpts};
#[cfg(target_os = "macos")]
use super::sandbox;
use super::{ToolContext, ToolResult};
use crate::util::truncate;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::time::Duration;
use tracing::debug;

pub fn tool() -> Tool {
    Tool::new("bash")
        .with_description(
            "Execute a shell command. Use for file exploration: grep, find, ls, head, wc, cat, etc. \
             Returns stdout, stderr, and exit code. \
             \
             **Each call spawns a fresh shell — shell state (cd, exports, aliases) does NOT \
             persist across calls.** If you omit `working_dir`, Saturn spawns the command in \
             your private workspace automatically; you do NOT need to prefix `cd <workspace> &&`. \
             Pass `working_dir` only when you need a different directory (e.g. inside a git \
             worktree at `<workspace>/<repo>`)."
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The shell command to execute"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Timeout in milliseconds (default: 30000, max: 120000)"
                },
                "working_dir": {
                    "type": "string",
                    "description": "Working directory for this command. Omit to use your private workspace (when isolation is on) or the operator-configured default. Each call spawns a fresh shell, so this is the only way to choose a directory — `cd ... &&` prefixes don't persist across calls."
                }
            },
            "required": ["command"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'command'".into());
    };

    let timeout_ms = args
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(ctx.config.bash.default_timeout_ms)
        .min(ctx.config.bash.max_timeout_ms);

    // Working dir resolution: explicit arg > per-agent workspace > global config.
    let working_dir = args
        .get("working_dir")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| ctx.workspace_dir.map(|p| p.to_string_lossy().to_string()))
        .or_else(|| ctx.config.bash.working_dir.clone());

    if let Some(ref dir) = working_dir {
        if let Err(e) = ctx.sandbox.validate_path(std::path::Path::new(dir)) {
            return ToolResult::Error(format!("Sandbox: working_dir outside allowed paths: {}", e));
        }
        if ctx.protected_paths.is_protected(std::path::Path::new(dir)) {
            return ToolResult::Error(format!(
                "working_dir is protected and cannot be used by agents: {}",
                dir
            ));
        }
    }

    let cmd_preview = if command.len() > 80 {
        &command[..80]
    } else {
        command
    };
    debug!(
        agent_id = %ctx.agent_id,
        command = %cmd_preview,
        timeout_ms = %timeout_ms,
        working_dir = ?working_dir,
        "bash: executing command"
    );

    // Build extra_env. GitHub auth env is injected when a canvas-wide
    // connection is active: `gh` CLI picks up `GH_TOKEN`; `git` uses the
    // credential helper configured by `gh auth setup-git`. Commit identity
    // is set so `git commit` attributes to the connected account, not to
    // whatever default the agent user has.
    let mut extra_env: Vec<(&str, &str)> = Vec::new();
    let commit_email_owned;
    if let Some(gh) = ctx.github {
        extra_env.push(("GH_TOKEN", gh.access_token.as_str()));
        extra_env.push(("GITHUB_TOKEN", gh.access_token.as_str()));
        let commit_name = gh.github_name.as_deref().unwrap_or(&gh.github_login);
        commit_email_owned = gh
            .github_email
            .clone()
            .unwrap_or_else(|| format!("{}@users.noreply.github.com", gh.github_login));
        extra_env.push(("GIT_AUTHOR_NAME", commit_name));
        extra_env.push(("GIT_AUTHOR_EMAIL", commit_email_owned.as_str()));
        extra_env.push(("GIT_COMMITTER_NAME", commit_name));
        extra_env.push(("GIT_COMMITTER_EMAIL", commit_email_owned.as_str()));
    }

    let working_dir_path = working_dir.as_deref().map(std::path::Path::new);
    let result = run_oneshot(OneshotOpts {
        command,
        timeout: Duration::from_millis(timeout_ms),
        working_dir: working_dir_path,
        sandbox: ctx.sandbox,
        run_as_user: ctx.config.bash.user.as_deref(),
        extra_env: &extra_env,
        stdin: None,
    })
    .await;

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();

            // macOS: filter sandbox-exec deprecation warning
            #[cfg(target_os = "macos")]
            let stderr = if ctx.sandbox.enabled {
                sandbox::filter_seatbelt_warnings(&stderr)
            } else {
                stderr
            };

            let max_len = 50_000;
            let stdout = truncate(&stdout, max_len);
            let stderr = truncate(&stderr, max_len);

            debug!(
                agent_id = %ctx.agent_id,
                exit_code = %output.exit_code,
                stdout_len = %stdout.len(),
                stderr_len = %stderr.len(),
                "bash: command completed"
            );

            ToolResult::Success(json!({
                "status": "completed",
                "exit_code": output.exit_code,
                "stdout": stdout,
                "stderr": stderr
            }))
        }
        Err(OneshotError::Timeout(_)) => {
            debug!(
                agent_id = %ctx.agent_id,
                timeout_ms = %timeout_ms,
                "bash: command timed out"
            );
            ToolResult::Error(format!("Command timed out after {}ms", timeout_ms))
        }
        Err(OneshotError::Spawn(e)) => {
            debug!(agent_id = %ctx.agent_id, error = %e, "bash: spawn failed");
            ToolResult::Error(format!("Failed to spawn command: {}", e))
        }
        Err(OneshotError::Wait(e)) => {
            debug!(agent_id = %ctx.agent_id, error = %e, "bash: wait failed");
            ToolResult::Error(format!("Failed to execute command: {}", e))
        }
    }
}
