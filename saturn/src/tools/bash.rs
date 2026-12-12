//! bash tool — execute shell commands for exploration.
//!
//! Sandbox + spawn + timeout live in `super::oneshot`; this wraps that with
//! arg parsing, working-dir validation, GitHub env injection, and output
//! decode/filter/truncation into a `ToolResult`.

#[cfg(test)]
use super::oneshot::run_oneshot;
use super::oneshot::{OneshotError, OneshotOpts};
use super::read_file::resolve_path_from;
#[cfg(target_os = "macos")]
use super::sandbox;
use super::{ToolContext, ToolResult};
use crate::util::truncate;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::debug;

pub fn tool() -> Tool {
    Tool::new("bash")
        .with_description(
            "Returns stdout/stderr/exit code, or yields an agent-owned handle. Completion is pushed; do not poll. Piped stdin, no PTY; run long-lived commands in foreground. timeout_ms is a hard deadline. \
             Stdout may be lossy, not complete proof. Same-call originals: read the latest \
             matching command/cwd index in `$WS/.saturn-rtk/output/*.json`, then its streams; \
             never rerun side effects. \
             \
             Auto may isolate Cargo checks and Python tests offline; outputs temporary. Each call starts a fresh shell. \
             Omit `working_dir` for your default directory; no cd prefix is needed. \
             Relative working directories resolve there. With workspaces enabled, `$WS` is \
             your private workspace and `$SHARED` the shared one, both set in the command env."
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
                    "description": "Hard deadline in milliseconds (default: 900000, max: 900000); independent yield window"
                },
                "bypass_rtk": {
                    "type": "boolean",
                    "description": "Only set true if RTK-filtered output omits or truncates information you genuinely need; otherwise leave false. Returns uncompressed stdout for this call; both streams remain capped at 50,000 characters."
                },
                "working_dir": {
                    "type": "string",
                    "description": "Working directory for this command. Omit to use your private workspace (or the operator default). Relative values resolve in your workspace; not shell-expanded, so use a relative path, not `$WS`."
                }
            },
            "required": ["command"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'command'".into());
    };

    if args.get("raw").is_some() {
        return ToolResult::Error("Unknown argument".into());
    }
    let bypass_rtk = match args.get("bypass_rtk") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        _ => return ToolResult::Error("Invalid boolean argument".into()),
    };

    let timeout_ms = match validate_timeout(
        args,
        ctx.config.bash.default_timeout_ms,
        ctx.config.bash.max_timeout_ms,
    ) {
        Ok(t) => t,
        Err(e) => return ToolResult::Error(e),
    };

    // Working dir order: explicit arg > per-agent workspace > global config;
    // a relative explicit arg resolves like file-tool paths (workspace-first).
    let working_dir = effective_working_dir(
        args.get("working_dir").and_then(|v| v.as_str()),
        ctx.workspace_dir,
        ctx.config.bash.working_dir.as_deref(),
    );

    if let Some(ref dir) = working_dir {
        if let Err(error) =
            super::protected::validate_agent_tool_path(ctx, dir, "used as working_dir").await
        {
            return ToolResult::Error(error);
        }
    }

    let cmd_preview = truncate(command, 80);
    debug!(
        agent_id = %ctx.agent_id,
        command = %cmd_preview,
        timeout_ms = %timeout_ms,
        working_dir = ?working_dir,
        "bash: executing command"
    );

    let github_env = github_cli_env(ctx.github);
    let mut extra_env: Vec<(&str, &str)> = github_env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    extra_env.extend(workspace_env(ctx.workspace_dir, ctx.shared_dir));
    let rtk_env = super::bash_rtk::stats_env(ctx.workspace_dir);
    extra_env.extend(rtk_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let owner_marker = crate::agent_processes::cached_marker(ctx.pool, ctx.agent_id);
    match &owner_marker {
        Some(marker) => extra_env.push((crate::agent_processes::OWNER_ENV, marker.as_str())),
        None => tracing::warn!(
            agent_id = ctx.agent_id,
            "process owner unresolved; leftover processes will not be reaped"
        ),
    }

    let agent_ns = match super::agent_ns::try_from_bash_config(&ctx.config.bash) {
        Ok(ns) => ns,
        Err(error) => return ToolResult::Error(format!("isolation unavailable: {error}")),
    };
    let started = Instant::now();
    let session = match ctx
        .workspace
        .shells
        .manager()
        .start(
            ctx,
            OneshotOpts {
                command,
                timeout: Duration::from_millis(timeout_ms),
                working_dir: working_dir.as_deref(),
                sandbox: ctx.sandbox,
                run_as_user: ctx.config.bash.user.as_deref(),
                agent_ns: agent_ns.as_ref(),
                user_path_additions: &ctx.config.bash.user_path_additions,
                extra_env: &extra_env,
                stdin: None,
            },
        )
        .await
    {
        Ok(session) => session,
        Err(error) => return ToolResult::Error(error),
    };
    let mut foreground = super::shell_sessions::Foreground(session.clone(), true);
    session
        .wait(Duration::from_millis(
            ctx.config.bash.yield_ms.clamp(1, 900_000),
        ))
        .await;
    let result = if session.done.load(std::sync::atomic::Ordering::SeqCst) {
        session.result().await.map_err(OneshotError::Setup)
    } else {
        session.promote();
        foreground.1 = false;
        return ToolResult::Success(session.snapshot());
    };

    let tool_result = match result {
        Ok(mut output) => {
            let observation = super::bash_rtk::compact(
                ctx,
                command,
                bypass_rtk,
                &mut output,
                working_dir.as_deref(),
                started,
                Duration::from_millis(timeout_ms),
            )
            .await;
            if let Some(observation) = observation {
                let budget = Duration::from_millis(timeout_ms)
                    .saturating_sub(started.elapsed())
                    .min(Duration::from_millis(100));
                match tokio::time::timeout(
                    budget,
                    crate::db::record_rtk_observation(ctx.pool, &observation),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    _ => tracing::warn!("Canvas output reduction accounting unavailable"),
                }
            }
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();

            // macOS: filter sandbox-exec deprecation warning
            #[cfg(target_os = "macos")]
            let stderr = if ctx.sandbox.enabled {
                sandbox::filter_seatbelt_warnings(&stderr)
            } else {
                stderr
            };

            let mut payload = completed_payload(output.exit_code, &stdout, &stderr);
            payload["handle"] = json!(session.id);
            payload["running"] = json!(false);

            debug!(
                agent_id = %ctx.agent_id,
                exit_code = %output.exit_code,
                stdout_len = %stdout.len(),
                stderr_len = %stderr.len(),
                "bash: command completed"
            );

            ToolResult::Success(payload)
        }
        Err(OneshotError::Setup(message)) => ToolResult::Error(message),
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
    };
    // Stay armed across full-artifact reads, RTK and accounting awaits: an
    // interrupt there must still push the already-completed result exactly once.
    foreground.1 = false;
    tool_result
}

pub(super) fn completed_payload(exit_code: i32, stdout: &str, stderr: &str) -> Value {
    let max_len = 50_000;
    json!({
        "status": "completed",
        "exit_code": exit_code,
        "stdout_truncated": stdout.chars().count() > max_len,
        "stderr_truncated": stderr.chars().count() > max_len,
        "stdout": truncate(stdout, max_len),
        "stderr": truncate(stderr, max_len),
    })
}

/// Absent/null → default. Invalid or over-max errors the call — silently
/// defaulting or clamping reads as "my timeout was ignored" to the agent.
pub(super) fn validate_timeout(args: &Value, default_ms: u64, max_ms: u64) -> Result<u64, String> {
    let requested = match args.get("timeout_ms") {
        None | Some(Value::Null) => return Ok(default_ms.min(max_ms)),
        Some(v) => match v.as_u64() {
            Some(ms) if ms > 0 => ms,
            _ => {
                return Err(format!(
                    "Invalid timeout_ms {v}: must be a positive integer of milliseconds"
                ))
            }
        },
    };
    if requested > max_ms {
        return Err(format!(
            "timeout_ms {requested} exceeds the maximum {max_ms}; retry with a lower value"
        ));
    }
    Ok(requested)
}

/// Explicit arg (relative → workspace-first, like file tools) > per-agent
/// workspace > global config. None = spawn in the server process cwd.
fn effective_working_dir(
    explicit: Option<&str>,
    workspace_dir: Option<&Path>,
    config_working_dir: Option<&str>,
) -> Option<PathBuf> {
    match explicit {
        Some(dir) => Some(resolve_path_from(dir, workspace_dir, config_working_dir)),
        None => workspace_dir
            .map(Path::to_path_buf)
            .or_else(|| config_working_dir.map(PathBuf::from)),
    }
}

/// Returns the GitHub CLI and Git identity environment shared by shell callers.
pub(crate) fn github_cli_env(
    github: Option<&crate::github_app::GithubAuth>,
) -> Vec<(&'static str, String)> {
    let Some(github) = github else {
        return Vec::new();
    };
    vec![
        ("GH_TOKEN", github.token.clone()),
        ("GITHUB_TOKEN", github.token.clone()),
        ("GIT_AUTHOR_NAME", github.bot_login.clone()),
        ("GIT_AUTHOR_EMAIL", github.bot_email.clone()),
        ("GIT_COMMITTER_NAME", github.bot_login.clone()),
        ("GIT_COMMITTER_EMAIL", github.bot_email.clone()),
    ]
}

/// `$WS`/`$SHARED` let commands name workspace paths without the agent UUID.
fn workspace_env<'a>(
    workspace_dir: Option<&'a Path>,
    shared_dir: Option<&'a Path>,
) -> Vec<(&'static str, &'a str)> {
    let mut env = Vec::new();
    if let Some(ws) = workspace_dir.and_then(|p| p.to_str()) {
        env.push(("WS", ws));
    }
    if let Some(sd) = shared_dir.and_then(|p| p.to_str()) {
        env.push(("SHARED", sd));
    }
    env
}

#[cfg(test)]
mod tests {
    use super::{
        completed_payload, effective_working_dir, github_cli_env, validate_timeout, workspace_env,
    };
    use serde_json::json;
    use std::path::{Path, PathBuf};

    const WS: &str = "/workspace/agents/a1";

    #[test]
    fn capped_result_has_only_command_fields_and_no_filter_accounting() {
        let stderr = "G".repeat(60_000);
        let payload = completed_payload(0, "compact", &stderr);
        assert_eq!(payload["stderr_truncated"], true);
        assert_eq!(payload["stdout_truncated"], false);
        assert!(payload.get("rtk").is_none());
        assert!(payload.get("stdout_original_bytes").is_none());
        let serialized = payload.to_string();
        let head: String = serialized.chars().take(30_000).collect();
        for forbidden in ["rtk", "notice", "raw_stdout_path", "estimated_saved"] {
            assert!(!head.contains(forbidden));
        }
        assert!(payload["stderr"].as_str().unwrap().ends_with("…"));
    }

    #[test]
    fn long_timeouts_survive_up_to_the_default_max() {
        let cfg = crate::config::BashConfig::default();
        let args = json!({"timeout_ms": 900_000});
        assert_eq!(
            validate_timeout(&args, cfg.default_timeout_ms, cfg.max_timeout_ms),
            Ok(900_000)
        );
    }

    #[test]
    fn over_max_request_errors_instead_of_clamping() {
        let err = validate_timeout(&json!({"timeout_ms": 900_000}), 30_000, 120_000)
            .expect_err("over-max timeout_ms must error");
        assert_eq!(
            err,
            "timeout_ms 900000 exceeds the maximum 120000; retry with a lower value"
        );
        // Exactly max is allowed.
        assert_eq!(
            validate_timeout(&json!({"timeout_ms": 120_000}), 30_000, 120_000),
            Ok(120_000)
        );
    }

    #[test]
    fn invalid_timeout_ms_is_rejected_not_silently_defaulted() {
        for bad in [json!(-1), json!(300000.5), json!("300000"), json!(0)] {
            let rendered = bad.to_string();
            let err = validate_timeout(&json!({"timeout_ms": bad}), 30_000, 120_000)
                .expect_err("non-positive-integer timeout_ms must error");
            assert!(err.contains("Invalid timeout_ms"), "got: {err}");
            assert!(err.contains(&rendered), "must echo offender, got: {err}");
        }
        assert_eq!(
            validate_timeout(&json!({"timeout_ms": 5000}), 30_000, 120_000),
            Ok(5000)
        );
    }

    #[test]
    fn schema_timeout_description_tracks_config_defaults() {
        let cfg = crate::config::BashConfig::default();
        let tool = super::tool();
        let schema = tool.schema.expect("bash tool has a schema");
        let desc = schema["properties"]["timeout_ms"]["description"]
            .as_str()
            .expect("timeout_ms has a description");
        // Full fragment, not decimal prefixes: "default: 3000" must not pass.
        let fragment = format!(
            "(default: {}, max: {})",
            cfg.default_timeout_ms, cfg.max_timeout_ms
        );
        assert!(desc.contains(&fragment), "{desc}");
    }

    #[test]
    fn omitted_or_null_timeout_uses_default() {
        assert_eq!(
            validate_timeout(&json!({"command": "ls"}), 30_000, 120_000),
            Ok(30_000)
        );
        assert_eq!(
            validate_timeout(&json!({"timeout_ms": null}), 30_000, 120_000),
            Ok(30_000)
        );
        // Misconfigured default > max still respects the cap.
        assert_eq!(validate_timeout(&json!({}), 200_000, 120_000), Ok(120_000));
    }

    #[test]
    fn explicit_absolute_working_dir_passes_through() {
        let dir = effective_working_dir(Some("/tmp/x"), Some(Path::new(WS)), Some("/workspace"));
        assert_eq!(dir, Some(PathBuf::from("/tmp/x")));
    }

    #[test]
    fn explicit_relative_working_dir_resolves_in_workspace() {
        let dir = effective_working_dir(Some("myrepo"), Some(Path::new(WS)), Some("/workspace"));
        assert_eq!(dir, Some(PathBuf::from("/workspace/agents/a1/myrepo")));
    }

    #[test]
    fn omitted_working_dir_defaults_to_workspace_then_config() {
        let dir = effective_working_dir(None, Some(Path::new(WS)), Some("/workspace"));
        assert_eq!(dir, Some(PathBuf::from(WS)));
        let dir = effective_working_dir(None, None, Some("/workspace"));
        assert_eq!(dir, Some(PathBuf::from("/workspace")));
        assert_eq!(effective_working_dir(None, None, None), None);
    }

    #[test]
    fn explicit_relative_without_workspace_uses_config_working_dir() {
        let dir = effective_working_dir(Some("sub"), None, Some("/workspace"));
        assert_eq!(dir, Some(PathBuf::from("/workspace/sub")));
    }

    #[test]
    fn github_cli_env_is_empty_without_auth_and_complete_with_auth() {
        let auth = crate::github_app::GithubAuth {
            token: "token".into(),
            account_login: "account".into(),
            bot_login: "bot[bot]".into(),
            bot_email: "7+bot[bot]@users.noreply.github.com".into(),
            effective_repos: None,
            pat: false,
        };
        assert!(github_cli_env(None).is_empty());
        assert_eq!(
            github_cli_env(Some(&auth)),
            vec![
                ("GH_TOKEN", "token".into()),
                ("GITHUB_TOKEN", "token".into()),
                ("GIT_AUTHOR_NAME", "bot[bot]".into()),
                (
                    "GIT_AUTHOR_EMAIL",
                    "7+bot[bot]@users.noreply.github.com".into()
                ),
                ("GIT_COMMITTER_NAME", "bot[bot]".into()),
                (
                    "GIT_COMMITTER_EMAIL",
                    "7+bot[bot]@users.noreply.github.com".into()
                ),
            ]
        );
    }

    #[test]
    fn workspace_env_sets_ws_and_shared_when_isolated() {
        let env = workspace_env(Some(Path::new(WS)), Some(Path::new("/workspace/shared")));
        assert_eq!(env, vec![("WS", WS), ("SHARED", "/workspace/shared")]);
        assert!(workspace_env(None, None).is_empty());
    }

    #[tokio::test]
    async fn ws_and_shared_reach_the_shell() {
        let sandbox = crate::tools::sandbox::SandboxPolicy::default();
        let env = workspace_env(Some(Path::new(WS)), Some(Path::new("/workspace/shared")));
        let out = super::run_oneshot(super::OneshotOpts {
            command: "printenv WS SHARED",
            timeout: std::time::Duration::from_secs(5),
            working_dir: None,
            sandbox: &sandbox,
            run_as_user: None,
            agent_ns: None,
            user_path_additions: &[],
            extra_env: &env,
            stdin: None,
        })
        .await
        .expect("printenv must spawn");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "/workspace/agents/a1\n/workspace/shared\n"
        );
    }
}
