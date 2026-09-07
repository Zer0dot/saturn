//! Poll dispatch: run one due watcher end-to-end — shell `poll_command`
//! mode and the in-process `http_poll` mode.

use super::credentials::resolve_poll_credentials;
use super::diag::{combine_stdio_for_diag, truncate_for_diag};
use super::outcome::{
    advance_no_target, apply_tight_loop_floor, cfg_consecutive_after_error, compute_next_no_fire,
    handle_error, handle_fire, summarize_stderr,
};
use super::state_write::{apply_poll_outcome, vec_to_json_array};
use crate::api::integrations::{HttpPollConfig, WatcherConfig, WatcherRequest};
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, Integration, SqlitePool};
use crate::events::SystemEvent;
use crate::tools::oneshot::{run_oneshot, OneshotError, OneshotOpts};
use crate::tools::sandbox::SandboxPolicy;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{debug, warn};

/// Run one watcher poll end-to-end. Resolves the agent + workspace,
/// invokes `run_oneshot`, decides fire/no-fire, writes the post-poll
/// state, enqueues the inbox message and emits events when fired.
pub(super) async fn run_watcher_poll(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    config: &Arc<Config>,
    sandbox: &Arc<SandboxPolicy>,
    credential_key: &Arc<CredentialKey>,
    interrupt_map: &crate::InterruptMap,
    watcher: Integration,
) {
    // Capture wall-clock once so every state-write shares one timestamp
    // (Instant/elapsed below is separate — it measures actual run duration).
    let now_secs = chrono::Utc::now().timestamp();
    let cfg: WatcherConfig = match serde_json::from_value(watcher.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            warn!(
                integration_id = %watcher.id,
                error = %e,
                "watcher: config parse failed; cannot poll"
            );
            // Bump next_fire_at far out so we don't busy-loop on the bad row.
            apply_poll_outcome(
                pool,
                &watcher.id,
                now_secs + 300,
                None,
                now_secs,
                cfg_consecutive_after_error(0),
                &serde_json::json!([format!("config parse: {}", e)]),
                None,
                &db::WatcherPollDiag {
                    outcome: "config_error",
                    output: None,
                    duration_ms: None,
                },
                "watcher: failed to record config-parse error",
            )
            .await;
            return;
        }
    };

    if let Some(reference) = cfg
        .credential_refs
        .iter()
        .find(|reference| matches!(reference.name.as_str(), "HOME" | "PATH"))
    {
        handle_error(
            pool,
            &watcher.id,
            &cfg,
            now_secs,
            format!(
                "watcher credential env var '{}' is reserved for Saturn's target shell environment",
                reference.name
            ),
            "credential_error",
            None,
            None,
            &[],
        )
        .await;
        return;
    }

    // scope=self_only has one agent: pick first non-terminated, else
    // skip-and-advance to avoid busy-looping an orphan.
    let agents = match db::get_agents_for_integration(pool, &watcher.id).await {
        Ok(a) => a,
        Err(e) => {
            warn!(integration_id = %watcher.id, error = %e, "watcher: agent lookup failed");
            return;
        }
    };
    let target = agents
        .iter()
        .find(|a| !matches!(a.status, db::AgentStatus::Terminated));
    let target = match target {
        Some(a) => a,
        None => {
            debug!(integration_id = %watcher.id, "watcher: no live attached agent; advancing");
            advance_no_target(pool, &watcher.id, &cfg).await;
            return;
        }
    };

    // Workspace dir is per-agent if isolation is enabled, else None (bash
    // tool's fallback chain handles the legacy shared workspace).
    let workspace_dir: Option<PathBuf> = if config.workspace.enabled {
        let dir = PathBuf::from(&config.workspace.root)
            .join("agents")
            .join(&target.id);
        if !dir.exists() {
            // Don't auto-create: a missing dir means not dispatched yet;
            // skip-and-advance rather than poll in a phantom location.
            debug!(
                integration_id = %watcher.id,
                agent_id = %target.id,
                path = %dir.display(),
                "watcher: agent workspace not yet provisioned; advancing"
            );
            advance_no_target(pool, &watcher.id, &cfg).await;
            return;
        }
        Some(dir)
    } else {
        None
    };

    // Decrypt credential_refs; plaintext is owned here (extra_env's &str refs
    // borrow it). A failing credential aborts the poll, surfaced via last_errors.
    let credential_plaintext: Vec<(String, String)> =
        match resolve_poll_credentials(pool, credential_key, &watcher.id, &cfg.credential_refs)
            .await
        {
            Ok(v) => v,
            Err(summary) => {
                // Early credential-error path: no credentials decrypted yet,
                // so the scrub helper is a no-op. Pass an empty slice.
                handle_error(
                    pool,
                    &watcher.id,
                    &cfg,
                    now_secs,
                    summary,
                    "credential_error",
                    None,
                    None,
                    &[],
                )
                .await;
                return;
            }
        };

    // http_poll: request runs in-process so the secret never enters a
    // subprocess argv or /proc/<pid>/environ; branch before any shell spawns.
    if let Some(hp) = cfg.http_poll.clone() {
        run_http_poll(
            pool,
            events,
            config,
            sandbox,
            interrupt_map,
            &watcher,
            target,
            &cfg,
            &hp,
            workspace_dir.as_deref(),
            &credential_plaintext,
            now_secs,
        )
        .await;
        return;
    }

    // Owned Strings so extra_env's &str refs live long enough; cloned (not
    // moved) so credential_plaintext survives for the post-poll diag scrub —
    // must not leak into last_poll_output/last_errors.
    let mut env_owned: Vec<(String, String)> = vec![
        ("WATCHER_NAME".to_string(), watcher.title.clone()),
        ("WATCHER_ID".to_string(), watcher.id.clone()),
    ];
    env_owned.extend(credential_plaintext.iter().cloned());
    let extra_env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let started = Instant::now();
    let agent_ns = crate::tools::agent_ns::from_bash_config(&config.tools.bash);
    let result = run_oneshot(OneshotOpts {
        command: &cfg.poll_command,
        timeout: Duration::from_secs(cfg.timeout_seconds.max(1) as u64),
        working_dir: workspace_dir.as_deref(),
        sandbox,
        run_as_user: config.tools.bash.user.as_deref(),
        agent_ns: agent_ns.as_ref(),
        user_path_additions: &config.tools.bash.user_path_additions,
        extra_env: &extra_env,
        stdin: None,
    })
    .await;
    let elapsed = started.elapsed();

    match result {
        Ok(out) if out.exit_code == 0 && !out.stdout.is_empty() => {
            // Tight-loop detector: only the fire path hits this (no-fire/error
            // don't) — guards a poll misconfigured to fire on every reissue.
            apply_tight_loop_floor(&cfg, elapsed).await;
            let duration_ms = elapsed.as_millis() as i64;
            handle_fire(
                pool,
                events,
                config,
                interrupt_map,
                &watcher,
                target,
                &cfg,
                workspace_dir.as_deref(),
                out.stdout,
                now_secs,
                duration_ms,
                &credential_plaintext,
            )
            .await;
        }
        Ok(out) if out.exit_code == 0 => {
            // No fire — but tight-loop detector still applies for
            // misconfigured continuous-mode watchers that exit 0 instantly.
            apply_tight_loop_floor(&cfg, elapsed).await;
            let next_fire_at = compute_next_no_fire(&cfg, now_secs);
            // Success resets consecutive_errors but preserves last_errors as
            // a sliding window — agents still see prior failures after recovery.
            let preserved_last_errors = vec_to_json_array(&cfg.last_errors);
            let truncated_output = truncate_for_diag(&out.stdout, &credential_plaintext);
            let duration_ms = elapsed.as_millis() as i64;
            apply_poll_outcome(
                pool,
                &watcher.id,
                next_fire_at,
                None,
                now_secs,
                0,
                &preserved_last_errors,
                None,
                &db::WatcherPollDiag {
                    outcome: "no_fire",
                    output: Some(&truncated_output),
                    duration_ms: Some(duration_ms),
                },
                "watcher: failed to advance state after no-fire poll",
            )
            .await;
        }
        Ok(out) => {
            let stderr_summary = summarize_stderr(&out.stderr, out.exit_code);
            let combined = combine_stdio_for_diag(&out.stdout, &out.stderr, &credential_plaintext);
            handle_error(
                pool,
                &watcher.id,
                &cfg,
                now_secs,
                stderr_summary,
                "error",
                Some(&combined),
                Some(elapsed.as_millis() as i64),
                &credential_plaintext,
            )
            .await;
        }
        Err(OneshotError::Timeout(d)) => {
            let stderr_summary = format!("timeout after {:?}", d);
            handle_error(
                pool,
                &watcher.id,
                &cfg,
                now_secs,
                stderr_summary,
                "timeout",
                None,
                Some(elapsed.as_millis() as i64),
                &credential_plaintext,
            )
            .await;
        }
        Err(e) => {
            warn!(integration_id = %watcher.id, error = %e, "watcher: spawn/wait error");
            let stderr_summary = format!("spawn: {}", e);
            handle_error(
                pool,
                &watcher.id,
                &cfg,
                now_secs,
                stderr_summary,
                "error",
                None,
                Some(elapsed.as_millis() as i64),
                &credential_plaintext,
            )
            .await;
        }
    }
}

/// Output contract for an http_poll watcher's `post_process` shell: one JSON
/// object on stdout. All fields optional — `{}` (or empty/whitespace stdout)
/// means a successful poll that produced nothing to fire.
#[derive(Debug, Default, serde::Deserialize)]
struct PostProcessResult {
    /// Non-empty ⇒ fire with this string as the agent-facing payload.
    #[serde(default)]
    fire: Option<String>,
    /// New opaque cursor for the next `{{cursor}}`. Omitted ⇒ unchanged.
    #[serde(default)]
    cursor: Option<String>,
    /// Items to issue the credentialed `ack_request` for (one request per
    /// item); each item's fields template into the request as `{{field}}`.
    #[serde(default)]
    ack: Vec<serde_json::Value>,
}

/// Substitute `{{$credential}}`, `{{cursor}}`, and (for ack items) `{{field}}`
/// placeholders into a request-template string. The substituted output lives
/// only on the request stack frame — never persisted or logged.
fn render_request_template(
    template: &str,
    credential: Option<&str>,
    cursor: &str,
    item: Option<&serde_json::Value>,
) -> String {
    let mut out = template.to_string();
    if let Some(c) = credential {
        out = out.replace("{{$credential}}", c);
    }
    out = out.replace("{{cursor}}", cursor);
    if let Some(obj) = item.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let val = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let needle = ["{{", k, "}}"].concat();
            out = out.replace(&needle, &val);
        }
    }
    out
}

/// Substitute + perform one in-process credentialed request for an http_poll
/// watcher, through the shared SSRF/no-redirect chokepoint. `item` carries the
/// per-ack fields when issuing `ack_request`; pass `None` for the main poll.
async fn perform_watcher_request(
    req: &WatcherRequest,
    credential: Option<&str>,
    cursor: &str,
    item: Option<&serde_json::Value>,
    timeout: Duration,
    grants: &crate::tools::ssrf_guard::HostGrants,
) -> Result<(u16, String), String> {
    let url = render_request_template(&req.url, credential, cursor, item);
    let body = req
        .body
        .as_ref()
        .map(|b| render_request_template(b, credential, cursor, item));
    let headers: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                render_request_template(v, credential, cursor, item),
            )
        })
        .collect();
    // Credential already substituted inline via {{$credential}}, so pass
    // AuthKind::None (no header auth); body_is_json stays false since
    // Content-Type, if any, comes from the request's own headers.
    crate::tools::http_integration::send_guarded_request(
        &url,
        &req.method,
        crate::credentials::AuthKind::None,
        None,
        &headers,
        body,
        false,
        timeout,
        grants,
    )
    .await
}

/// Run one http_poll watcher poll: credentialed fetch in-process → non-
/// credentialed `post_process` shell (response on stdin) → persist cursor →
/// credentialed acks → fire/advance. Credential never touches argv or environ.
#[allow(clippy::too_many_arguments)]
async fn run_http_poll(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    config: &Arc<Config>,
    sandbox: &Arc<SandboxPolicy>,
    interrupt_map: &crate::InterruptMap,
    watcher: &Integration,
    target: &db::Agent,
    cfg: &WatcherConfig,
    hp: &HttpPollConfig,
    workspace_dir: Option<&std::path::Path>,
    credentials: &[(String, String)],
    now_secs: i64,
) {
    // Single credential maps to `{{$credential}}`; None when the watcher
    // polls an unauthenticated URL.
    let credential = credentials.first().map(|(_, v)| v.as_str());
    let cursor = hp.cursor.clone().unwrap_or_default();
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1) as u64);
    let started = Instant::now();
    // Watcher polls run unattended; grants come from the owning agent's
    // approvals, so an unapproved private host stays blocked here too.
    let grants = crate::tools::ssrf_guard::agent_host_grants(pool, &target.id).await;

    // 1. Credentialed fetch, in-process.
    let (status, resp_body) =
        match perform_watcher_request(&hp.request, credential, &cursor, None, timeout, &grants)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                handle_error(
                    pool,
                    &watcher.id,
                    cfg,
                    now_secs,
                    format!("http_poll request failed: {}", e),
                    "error",
                    None,
                    Some(started.elapsed().as_millis() as i64),
                    credentials,
                )
                .await;
                return;
            }
        };
    if !(200..300).contains(&status) {
        let diag = truncate_for_diag(resp_body.as_bytes(), credentials);
        handle_error(
            pool,
            &watcher.id,
            cfg,
            now_secs,
            format!("http_poll upstream returned HTTP {}", status),
            "error",
            Some(&diag),
            Some(started.elapsed().as_millis() as i64),
            credentials,
        )
        .await;
        return;
    }

    // 2. Non-credentialed post_process: body on stdin, no credential in env.
    let extra_env: Vec<(&str, &str)> = vec![
        ("WATCHER_NAME", watcher.title.as_str()),
        ("WATCHER_ID", watcher.id.as_str()),
    ];
    let agent_ns = crate::tools::agent_ns::from_bash_config(&config.tools.bash);
    let pp = run_oneshot(OneshotOpts {
        command: &hp.post_process,
        timeout,
        working_dir: workspace_dir,
        sandbox,
        run_as_user: config.tools.bash.user.as_deref(),
        agent_ns: agent_ns.as_ref(),
        user_path_additions: &config.tools.bash.user_path_additions,
        extra_env: &extra_env,
        stdin: Some(resp_body.as_bytes()),
    })
    .await;
    let elapsed = started.elapsed();

    let pp_out = match pp {
        Ok(out) if out.exit_code == 0 => out,
        Ok(out) => {
            let summary = summarize_stderr(&out.stderr, out.exit_code);
            let combined = combine_stdio_for_diag(&out.stdout, &out.stderr, credentials);
            handle_error(
                pool,
                &watcher.id,
                cfg,
                now_secs,
                summary,
                "error",
                Some(&combined),
                Some(elapsed.as_millis() as i64),
                credentials,
            )
            .await;
            return;
        }
        Err(OneshotError::Timeout(d)) => {
            handle_error(
                pool,
                &watcher.id,
                cfg,
                now_secs,
                format!("post_process timeout after {:?}", d),
                "timeout",
                None,
                Some(elapsed.as_millis() as i64),
                credentials,
            )
            .await;
            return;
        }
        Err(e) => {
            handle_error(
                pool,
                &watcher.id,
                cfg,
                now_secs,
                format!("post_process spawn: {}", e),
                "error",
                None,
                Some(elapsed.as_millis() as i64),
                credentials,
            )
            .await;
            return;
        }
    };

    // 3. Parse the post_process result. Empty/whitespace stdout = no fire.
    let result: PostProcessResult = if pp_out.stdout.iter().all(u8::is_ascii_whitespace) {
        PostProcessResult::default()
    } else {
        match serde_json::from_slice(&pp_out.stdout) {
            Ok(r) => r,
            Err(e) => {
                let diag = truncate_for_diag(&pp_out.stdout, credentials);
                handle_error(
                    pool,
                    &watcher.id,
                    cfg,
                    now_secs,
                    format!("post_process did not emit valid JSON: {}", e),
                    "error",
                    Some(&diag),
                    Some(elapsed.as_millis() as i64),
                    credentials,
                )
                .await;
                return;
            }
        }
    };

    // 4. Persist cursor even on no-fire, so a dropped message still advances.
    if let Some(new_cursor) = result.cursor.as_deref() {
        if hp.cursor.as_deref() != Some(new_cursor) {
            if let Err(e) = db::set_watcher_poll_cursor(pool, &watcher.id, new_cursor).await {
                warn!(
                    integration_id = %watcher.id,
                    error = %e,
                    "watcher: failed to persist http_poll cursor"
                );
            }
        }
    }

    // 5. Best-effort credentialed acks — a failed ack must never suppress fire.
    if let Some(ack_req) = &hp.ack_request {
        for item in &result.ack {
            if let Err(e) =
                perform_watcher_request(ack_req, credential, &cursor, Some(item), timeout, &grants)
                    .await
            {
                debug!(
                    integration_id = %watcher.id,
                    error = %e,
                    "watcher: http_poll ack request failed"
                );
            }
        }
    }

    // 6. Fire (non-empty payload) or advance the no-fire state.
    apply_tight_loop_floor(cfg, elapsed).await;
    match result.fire {
        Some(fire) if !fire.is_empty() => {
            handle_fire(
                pool,
                events,
                config,
                interrupt_map,
                watcher,
                target,
                cfg,
                workspace_dir,
                fire.into_bytes(),
                now_secs,
                elapsed.as_millis() as i64,
                credentials,
            )
            .await;
        }
        _ => {
            let next_fire_at = compute_next_no_fire(cfg, now_secs);
            let preserved_last_errors = vec_to_json_array(&cfg.last_errors);
            let truncated_output = truncate_for_diag(&pp_out.stdout, credentials);
            apply_poll_outcome(
                pool,
                &watcher.id,
                next_fire_at,
                None,
                now_secs,
                0,
                &preserved_last_errors,
                None,
                &db::WatcherPollDiag {
                    outcome: "no_fire",
                    output: Some(&truncated_output),
                    duration_ms: Some(elapsed.as_millis() as i64),
                },
                "watcher: failed to advance after http_poll no-fire",
            )
            .await;
        }
    }
}
