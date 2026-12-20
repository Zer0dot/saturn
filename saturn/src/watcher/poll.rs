//! Poll dispatch: run one due watcher end-to-end — shell `poll_command`
//! mode and the in-process `http_poll` mode.

use super::communication;
use super::credentials::{resolve_poll_credentials, PollCredentials};
use super::diag::{combine_stdio_for_diag, truncate_for_diag};
use super::outcome::{
    advance_no_target, apply_tight_loop_floor, cfg_consecutive_after_error, compute_next_no_fire,
    handle_error, handle_fire, preserved_last_errors, summarize_stderr, STDOUT_INLINE_CAP,
};
use super::state_write::{apply_poll_outcome, vec_to_json_array};
use crate::api::integrations::{HttpPollConfig, WatcherConfig, WatcherRequest};
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, Integration, SqlitePool};
use crate::events::SystemEvent;
use crate::tools::oneshot::{run_oneshot, OneshotError, OneshotOpts};
use crate::tools::sandbox::SandboxPolicy;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{debug, warn};

pub(super) struct PollContext<'a> {
    pub pool: &'a SqlitePool,
    pub events: &'a broadcast::Sender<SystemEvent>,
    pub config: &'a Arc<Config>,
    pub sandbox: &'a Arc<SandboxPolicy>,
    pub credential_key: &'a Arc<CredentialKey>,
    pub github_token_cache: &'a crate::github_app::GithubTokenCache,
    pub interrupt_map: &'a crate::InterruptMap,
}

/// Per-poll identity shared by every outcome write of one poll.
struct PollRun<'a> {
    pool: &'a SqlitePool,
    id: &'a str,
    cfg: &'a WatcherConfig,
    now_secs: i64,
}

impl PollRun<'_> {
    /// `handle_error` for this poll; `scrub` is the caller's exact secret set.
    async fn err(
        &self,
        summary: String,
        outcome: &str,
        output: Option<&str>,
        duration_ms: Option<i64>,
        scrub: &[(String, String)],
    ) {
        handle_error(
            self.pool,
            self.id,
            self.cfg,
            self.now_secs,
            summary,
            outcome,
            output,
            duration_ms,
            scrub,
        )
        .await;
    }

    /// Successful poll with nothing to fire: reset errors, keep the window.
    async fn record_no_fire(
        &self,
        stdout: &[u8],
        duration_ms: i64,
        scrub: &[(String, String)],
        failure_msg: &'static str,
    ) {
        let next_fire_at = compute_next_no_fire(self.cfg, self.now_secs);
        let preserved_last_errors = vec_to_json_array(&preserved_last_errors(self.cfg));
        let truncated_output = truncate_for_diag(stdout, scrub);
        apply_poll_outcome(
            self.pool,
            self.id,
            next_fire_at,
            None,
            self.now_secs,
            0,
            &preserved_last_errors,
            None,
            &db::WatcherPollDiag {
                outcome: "no_fire",
                output: Some(&truncated_output),
                duration_ms: Some(duration_ms),
            },
            failure_msg,
        )
        .await;
    }
}

/// Run a watcher shell under the bash tool's user, namespace and sandbox.
async fn spawn_shell(
    config: &Config,
    sandbox: &Arc<SandboxPolicy>,
    command: &str,
    timeout: Duration,
    working_dir: Option<&std::path::Path>,
    extra_env: &[(&str, &str)],
    stdin: Option<&[u8]>,
) -> Result<crate::tools::oneshot::OneshotOutput, OneshotError> {
    let agent_ns = crate::tools::agent_ns::try_from_bash_config(&config.tools.bash)
        .map_err(OneshotError::Setup)?;
    run_oneshot(OneshotOpts {
        command,
        timeout,
        working_dir,
        sandbox,
        run_as_user: config.tools.bash.user.as_deref(),
        agent_ns: agent_ns.as_ref(),
        user_path_additions: &config.tools.bash.user_path_additions,
        extra_env,
        stdin,
    })
    .await
}

/// Run one watcher poll end-to-end. Resolves the agent + workspace,
/// invokes `run_oneshot`, decides fire/no-fire, writes the post-poll
/// state, enqueues the inbox message and emits events when fired.
pub(super) async fn run_watcher_poll(ctx: PollContext<'_>, watcher: Integration) {
    let PollContext {
        pool,
        events,
        config,
        sandbox,
        credential_key,
        github_token_cache,
        interrupt_map,
    } = ctx;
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

    let run = PollRun {
        pool,
        id: &watcher.id,
        cfg: &cfg,
        now_secs,
    };

    if let Some(reference) = cfg
        .credential_refs
        .iter()
        .find(|reference| matches!(reference.name.as_str(), "HOME" | "PATH"))
    {
        run.err(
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
    // Never retarget a private chat inbox to a secondary attachment.
    let chat_owner = matches!(
        watcher.config["common_install"]["slug"].as_str(),
        Some("discord" | "slack")
    );
    let target = agents.iter().find(|a| {
        !matches!(a.status, db::AgentStatus::Terminated)
            && (!chat_owner
                || (watcher.created_by_kind == "agent" && watcher.created_by_id == a.id))
    });
    let target = match target {
        Some(a) => a,
        None => {
            advance_no_target(pool, &watcher, &cfg, "skipped_no_target").await;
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
            advance_no_target(pool, &watcher, &cfg, "skipped_no_workspace").await;
            return;
        }
        Some(dir)
    } else {
        None
    };

    if matches!(
        cfg.last_poll_outcome.as_deref(),
        Some("skipped_no_target" | "skipped_no_workspace")
    ) {
        debug!(integration_id = %watcher.id, watcher_name = %watcher.title,
            agent_id = %target.id, "watcher: target ready; resuming polling");
    }

    // Decrypt credential_refs; plaintext is owned here (extra_env's &str refs
    // borrow it). A failing credential aborts the poll, surfaced via last_errors.
    let resolved_credentials =
        match resolve_poll_credentials(pool, credential_key, &watcher.id, &cfg.credential_refs)
            .await
        {
            Ok(v) => v,
            Err(summary) => {
                // Early credential-error path: no credentials decrypted yet,
                // so the scrub helper is a no-op. Pass an empty slice.
                run.err(summary, "credential_error", None, None, &[]).await;
                return;
            }
        };

    if let Some(chat) = crate::tools::mcp_catalog::Chat::installed(&watcher.config) {
        super::realtime::run(
            &ctx,
            &watcher,
            target,
            &cfg,
            workspace_dir.as_deref(),
            &resolved_credentials.plaintext,
            chat,
        )
        .await;
        return;
    }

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
            &resolved_credentials,
            now_secs,
        )
        .await;
        return;
    }

    let credential_plaintext = resolved_credentials.plaintext;
    let script_base = workspace_dir
        .clone()
        .or_else(|| config.tools.bash.working_dir.as_ref().map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok());
    let native = config.selfhost.native;
    let base = script_base.as_deref();
    let launch = crate::approval::Launch {
        pool,
        events: Some(events),
        native,
        kind: crate::approval::LaunchKind::Watcher,
        owner: &watcher.created_by_id,
        key: &cfg.poll_command,
        base,
        launcher: None,
        judges: None,
        protected: None,
    };
    let drift = crate::approval::launch_drift(&launch).await.err();
    if let Some(reason) = drift {
        super::outcome::disable_for_script_drift(pool, &cfg, &watcher.id, now_secs, &reason).await;
        return;
    }

    // One deadline covers inherited auth and the shell; auth failure may still
    // fall back to an unauthenticated shell when budget remains.
    let started = Instant::now();
    let budget = Duration::from_secs(cfg.timeout_seconds.max(1) as u64);
    let deadline = tokio::time::Instant::from_std(started + budget);
    let github = match tokio::time::timeout_at(
        deadline,
        crate::executor::resolve_github_auth(
            pool,
            credential_key,
            &config.github,
            github_token_cache,
            &target.id,
        ),
    )
    .await
    {
        Ok(github) => github,
        Err(_) => {
            run.err(
                format!("timeout after {:?}", budget),
                "timeout",
                None,
                Some(started.elapsed().as_millis() as i64),
                &credential_plaintext,
            )
            .await;
            return;
        }
    };
    let github_env = crate::tools::bash::github_cli_env(github.as_ref());

    // Owned Strings so extra_env's &str refs live long enough; cloned (not
    // moved) so credential_plaintext survives for the post-poll diag scrub —
    // must not leak into last_poll_output/last_errors.
    let mut env_owned: Vec<(String, String)> = vec![
        ("WATCHER_NAME".to_string(), watcher.title.clone()),
        ("WATCHER_ID".to_string(), watcher.id.clone()),
    ];
    env_owned.extend(credential_plaintext.iter().cloned());
    let explicit_names: HashSet<&str> = credential_plaintext
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    // GH_TOKEN and GITHUB_TOKEN are one GitHub CLI precedence group: gh
    // prefers GH_TOKEN, so an explicit value for either must suppress both
    // inherited aliases rather than merely its exact spelling.
    let explicit_github_token =
        explicit_names.contains("GH_TOKEN") || explicit_names.contains("GITHUB_TOKEN");
    env_owned.extend(
        github_env
            .iter()
            .filter(|(key, _)| {
                !explicit_names.contains(*key)
                    && (!matches!(*key, "GH_TOKEN" | "GITHUB_TOKEN") || !explicit_github_token)
            })
            .map(|(key, value)| ((*key).to_string(), value.clone())),
    );
    let mut diagnostic_plaintext = credential_plaintext.clone();
    if let Some(github) = github.as_ref() {
        diagnostic_plaintext.push(("GH_TOKEN".to_string(), github.token.clone()));
    }
    let extra_env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        run.err(
            format!("timeout after {:?}", budget),
            "timeout",
            None,
            Some(started.elapsed().as_millis() as i64),
            &diagnostic_plaintext,
        )
        .await;
        return;
    }
    let result = spawn_shell(
        config,
        sandbox,
        &cfg.poll_command,
        remaining,
        workspace_dir.as_deref(),
        &extra_env,
        None,
    )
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
                &diagnostic_plaintext,
                None,
            )
            .await;
        }
        Ok(out) if out.exit_code == 0 => {
            // No fire — but tight-loop detector still applies for
            // misconfigured continuous-mode watchers that exit 0 instantly.
            apply_tight_loop_floor(&cfg, elapsed).await;
            run.record_no_fire(
                &out.stdout,
                elapsed.as_millis() as i64,
                &diagnostic_plaintext,
                "watcher: failed to advance state after no-fire poll",
            )
            .await;
        }
        Ok(out) => {
            let stderr_summary =
                summarize_stderr(&out.stderr, out.exit_code, &diagnostic_plaintext);
            let combined = combine_stdio_for_diag(&out.stdout, &out.stderr, &diagnostic_plaintext);
            run.err(
                stderr_summary,
                "error",
                Some(&combined),
                Some(elapsed.as_millis() as i64),
                &diagnostic_plaintext,
            )
            .await;
        }
        Err(OneshotError::Timeout(d)) => {
            let stderr_summary = format!("timeout after {:?}", d);
            run.err(
                stderr_summary,
                "timeout",
                None,
                Some(elapsed.as_millis() as i64),
                &diagnostic_plaintext,
            )
            .await;
        }
        Err(e) => {
            warn!(integration_id = %watcher.id, error = %e, "watcher: spawn/wait error");
            let stderr_summary = format!("spawn: {}", e);
            run.err(
                stderr_summary,
                "error",
                None,
                Some(elapsed.as_millis() as i64),
                &diagnostic_plaintext,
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
    resolved_credentials: &PollCredentials,
    now_secs: i64,
) {
    let run = PollRun {
        pool,
        id: &watcher.id,
        cfg,
        now_secs,
    };
    // Single credential maps to `{{$credential}}`; None when the watcher
    // polls an unauthenticated URL.
    let credentials = &resolved_credentials.plaintext;
    let credential = credentials.first().map(|(_, v)| v.as_str());
    let cursor = hp.cursor.clone().unwrap_or_default();
    let adapter = communication::adapter(watcher, cfg, hp);
    if adapter.is_some_and(|a| !(a.valid_request)(credential, &cursor)) {
        run.err(
            "Invalid catalog poll credential or cursor".into(),
            "credential_error",
            None,
            None,
            credentials,
        )
        .await;
        return;
    }
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1) as u64);
    let started = Instant::now();
    // Watcher polls run unattended; grants come from the owning agent's
    // approvals, so an unapproved private host stays blocked here too.
    let grants = crate::tools::ssrf_guard::agent_host_grants(pool, &target.id).await;

    // 1. Credentialed fetch, in-process.
    let response = if adapter.is_some() {
        let url = render_request_template(&hp.request.url, credential, &cursor, None);
        match crate::tools::http_integration::send_guarded_get_response(&url, timeout, &grants)
            .await
        {
            Ok(response) => communication::read_response(response).await,
            Err(error) => Err(error),
        }
    } else {
        perform_watcher_request(&hp.request, credential, &cursor, None, timeout, &grants).await
    };
    let (status, resp_body) = match response {
        Ok(v) => v,
        Err(e) => {
            run.err(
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
        run.err(
            format!("http_poll upstream returned HTTP {}", status),
            "error",
            Some(&diag),
            Some(started.elapsed().as_millis() as i64),
            credentials,
        )
        .await;
        return;
    }

    let observed_at = chrono::Utc::now().timestamp();
    let updates = if let Some(adapter) = adapter {
        match (adapter.parse)(status, &resp_body, &cursor) {
            Some(updates) if updates.next_cursor().is_some() => Some(updates),
            Some(_) => {
                let elapsed = started.elapsed();
                apply_tight_loop_floor(cfg, elapsed).await;
                run.record_no_fire(
                    b"",
                    elapsed.as_millis() as i64,
                    credentials,
                    "watcher: failed to advance after empty catalog poll",
                )
                .await;
                return;
            }
            None => {
                run.err(
                    "Invalid catalog poll response".into(),
                    "error",
                    None,
                    Some(started.elapsed().as_millis() as i64),
                    credentials,
                )
                .await;
                return;
            }
        }
    } else {
        None
    };

    // 2. Non-credentialed post_process: body on stdin, no credential in env.
    let extra_env: Vec<(&str, &str)> = vec![
        ("WATCHER_NAME", watcher.title.as_str()),
        ("WATCHER_ID", watcher.id.as_str()),
    ];
    let pp = spawn_shell(
        config,
        sandbox,
        &hp.post_process,
        timeout,
        workspace_dir,
        &extra_env,
        Some(resp_body.as_bytes()),
    )
    .await;
    let elapsed = started.elapsed();

    let pp_out = match pp {
        Ok(out) if out.exit_code == 0 => out,
        Ok(out) => {
            let summary = summarize_stderr(&out.stderr, out.exit_code, credentials);
            let combined = combine_stdio_for_diag(&out.stdout, &out.stderr, credentials);
            run.err(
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
            run.err(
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
            run.err(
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
    let mut result: PostProcessResult = if pp_out.stdout.iter().all(u8::is_ascii_whitespace) {
        PostProcessResult::default()
    } else {
        match serde_json::from_slice(&pp_out.stdout) {
            Ok(r) => r,
            Err(e) => {
                let diag = truncate_for_diag(&pp_out.stdout, credentials);
                run.err(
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

    let delivery = if target.id == watcher.created_by_id && cfg.on_fire_message.contains("{stdout}")
    {
        match (
            &updates,
            &result.fire,
            resolved_credentials.first_encrypted_digest,
        ) {
            (Some(updates), Some(fire), Some(digest)) => updates
                .delivery(fire, &cursor, digest, observed_at)
                .filter(|(payload, _)| payload.len() <= STDOUT_INLINE_CAP)
                .map(|(fire, delivery)| {
                    result.fire = Some(fire);
                    delivery
                }),
            _ => None,
        }
    } else {
        None
    };

    // A typed delivery commits its cursor with the inbox message.
    if adapter.is_some() {
        if let Some(next_cursor) = updates
            .as_ref()
            .filter(|_| delivery.is_none())
            .and_then(|updates| updates.next_cursor())
        {
            let error = match db::advance_communication_poll_cursor(
                pool,
                &watcher.id,
                &cursor,
                next_cursor,
            )
            .await
            {
                Ok(true) => None,
                Ok(false) => Some("catalog poll cursor changed before delivery".to_owned()),
                Err(error) => {
                    warn!(integration_id = %watcher.id, %error, "watcher: failed to advance catalog cursor");
                    Some("Failed to persist catalog poll cursor".to_owned())
                }
            };
            if let Some(error) = error {
                run.err(
                    error,
                    "error",
                    None,
                    Some(elapsed.as_millis() as i64),
                    credentials,
                )
                .await;
                return;
            }
        }
    } else if let Some(new_cursor) = result.cursor.as_deref() {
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

    let ack_items = &result.ack;
    let acknowledge = || async {
        if let Some(ack_req) = &hp.ack_request {
            for item in ack_items {
                if let Err(error) = perform_watcher_request(
                    ack_req,
                    credential,
                    &cursor,
                    Some(item),
                    timeout,
                    &grants,
                )
                .await
                {
                    debug!(integration_id = %watcher.id, %error, "watcher: http_poll ack request failed");
                }
            }
        }
    };
    // Typed polls acknowledge only after the inbox transaction commits.
    if delivery.is_none() {
        acknowledge().await;
    }

    apply_tight_loop_floor(cfg, elapsed).await;
    match result.fire {
        Some(fire) if !fire.is_empty() => {
            let fired = handle_fire(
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
                delivery.as_ref().map(super::outcome::Delivery::Reply),
            )
            .await;
            if fired && delivery.is_some() {
                acknowledge().await;
            }
        }
        _ => {
            run.record_no_fire(
                &pp_out.stdout,
                elapsed.as_millis() as i64,
                credentials,
                "watcher: failed to advance after http_poll no-fire",
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::integrations::WatcherConfig;
    use crate::db::GithubRepo;
    use sha2::{Digest, Sha256};
    use std::sync::Arc as StdArc;
    use tokio::sync::{Barrier, Semaphore};

    #[tokio::test]
    async fn native_watcher_shell_runs_in_its_workspace_with_scrubbed_env() {
        let canary = "SATURN_NATIVE_WATCHER_CANARY";
        unsafe { std::env::set_var(canary, "leaked") };
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let out = spawn_shell(
            &Config::default(),
            &Arc::new(SandboxPolicy::default()),
            &format!("pwd -P; printenv {canary} || echo scrubbed; [[ -n $WATCH ]] && echo $WATCH"),
            Duration::from_secs(10),
            Some(&ws),
            &[("WATCH", "on")],
            None,
        )
        .await
        .expect("native watcher shell runs");
        unsafe { std::env::remove_var(canary) };
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{}\nscrubbed\non\n", ws.display())
        );
    }

    async fn test_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::config::DatabaseConfig {
            path: dir.path().join("watcher.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let pool = crate::create_pool(&config).await.unwrap();
        crate::run_migrations(&pool).await.unwrap();
        (dir, pool)
    }

    async fn test_agent(pool: &SqlitePool, title: &str) -> db::Agent {
        db::create_agent(pool, title, None, None, None, None, None, None, false)
            .await
            .unwrap()
    }

    fn watcher_config(command: String) -> WatcherConfig {
        WatcherConfig {
            poll_command: command,
            interval_seconds: 30,
            on_fire_message: "result={stdout}".into(),
            timeout_seconds: 5,
            description: None,
            persistent: true,
            priority: false,
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            last_errors_version: 1,
            credential_refs: vec![],
            last_poll_outcome: None,
            last_poll_output: None,
            last_poll_duration_ms: None,
            http_poll: None,
        }
    }

    async fn test_watcher(
        pool: &SqlitePool,
        agent: &db::Agent,
        config: WatcherConfig,
    ) -> Integration {
        test_watcher_for_target(pool, agent, agent, config).await
    }

    async fn test_watcher_for_target(
        pool: &SqlitePool,
        creator: &db::Agent,
        target: &db::Agent,
        config: WatcherConfig,
    ) -> Integration {
        let config = serde_json::to_string(&config).unwrap();
        let watcher = db::create_integration(
            pool,
            "watcher",
            "watcher",
            "test-watcher",
            &config,
            true,
            "self_only",
            "agent",
            &creator.id,
        )
        .await
        .unwrap();
        db::create_agent_integration(pool, &target.id, &watcher.id)
            .await
            .unwrap();
        watcher
    }

    fn app_config(api_base: Option<String>) -> Arc<Config> {
        let mut config = Config::default();
        config.workspace.enabled = false;
        config.github.app_id = Some("123".into());
        config.github.app_slug = Some("test-app".into());
        config.github.private_key = Some(crate::github_app::test_support::TEST_KEY.into());
        if let Some(api_base) = api_base {
            config.github.api_base = api_base;
        }
        Arc::new(config)
    }

    async fn install_app(pool: &SqlitePool) {
        db::save_github_installation(
            pool,
            77,
            "acme",
            Some("Organization"),
            "test-app",
            "test-app[bot]",
            Some(99),
            Some("selected"),
            None,
        )
        .await
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_poll(
        pool: &SqlitePool,
        events: &broadcast::Sender<SystemEvent>,
        config: &Arc<Config>,
        sandbox: &Arc<SandboxPolicy>,
        key: &Arc<CredentialKey>,
        cache: &crate::github_app::GithubTokenCache,
        interrupts: &crate::InterruptMap,
        watcher: Integration,
    ) {
        run_watcher_poll(
            PollContext {
                pool,
                events,
                config,
                sandbox,
                credential_key: key,
                github_token_cache: cache,
                interrupt_map: interrupts,
            },
            watcher,
        )
        .await;
    }

    fn token_hash(token: &str) -> String {
        format!("{:x}", Sha256::digest(token.as_bytes()))
    }

    #[tokio::test]
    async fn selected_attached_target_controls_app_scope_and_delivery() {
        let (_dir, pool) = test_pool().await;
        install_app(&pool).await;
        let creator = test_agent(&pool, "creator").await;
        let target = test_agent(&pool, "target").await;
        db::set_repo_pool(
            &pool,
            &[GithubRepo {
                id: 10,
                full_name: "acme/base".into(),
            }],
        )
        .await
        .unwrap();
        db::add_agent_repo_extra(
            &pool,
            &creator.id,
            &GithubRepo {
                id: 11,
                full_name: "acme/creator".into(),
            },
        )
        .await
        .unwrap();
        db::add_agent_repo_extra(
            &pool,
            &target.id,
            &GithubRepo {
                id: 22,
                full_name: "acme/target".into(),
            },
        )
        .await
        .unwrap();
        let watcher = test_watcher_for_target(
            &pool,
            &creator,
            &target,
            watcher_config("printf %s \"$GH_TOKEN\"".into()),
        )
        .await;
        assert_ne!(watcher.created_by_id, target.id);
        assert_eq!(
            db::get_agents_for_integration(&pool, &watcher.id)
                .await
                .unwrap()
                .iter()
                .map(|agent| agent.id.as_str())
                .collect::<Vec<_>>(),
            vec![target.id.as_str()],
            "the sole live attachment is the selected target, independent of row order"
        );

        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/77/access_tokens"))
            .and(body_json(serde_json::json!({"repository_ids": [10, 22]})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "target-token",
                "expires_at": "2099-01-01T00:00:00Z"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let cache = crate::github_app::GithubTokenCache::new();
        let config = app_config(Some(server.uri()));
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });
        let key = Arc::new(CredentialKey::from_secret("selected-target-test-key"));
        let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (events, _) = broadcast::channel(64);

        run_poll(
            &pool,
            &events,
            &config,
            &sandbox,
            &key,
            &cache,
            &interrupts,
            watcher,
        )
        .await;

        let creator_inbox = db::get_agent_inbox(&pool, &creator.id, true).await.unwrap();
        let target_inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
        assert!(
            creator_inbox.is_empty(),
            "creator must not receive the fire"
        );
        assert_eq!(target_inbox.len(), 1);
        assert!(target_inbox[0].payload.contains("target-token"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&requests[0].body).unwrap(),
            serde_json::json!({"repository_ids": [10, 22]}),
            "scope must come from the selected attached target, not the creator"
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn later_poll_and_new_runtime_resolve_fresh_scope_without_persistence() {
        let (_dir, pool) = test_pool().await;
        install_app(&pool).await;
        let agent = test_agent(&pool, "target").await;
        let watcher = test_watcher(
            &pool,
            &agent,
            watcher_config("printf %s \"$GH_TOKEN\" | sha256sum | cut -d' ' -f1".into()),
        )
        .await;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let response_number = StdArc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/app/installations/77/access_tokens"))
            .respond_with({
                let response_number = response_number.clone();
                move |_: &wiremock::Request| {
                    let index = response_number.fetch_add(1, Ordering::SeqCst);
                    let token = ["scope-one-token", "scope-two-token", "runtime-two-token"][index];
                    ResponseTemplate::new(201).set_body_json(serde_json::json!({
                        "token": token,
                        "expires_at": "2099-01-01T00:00:00Z"
                    }))
                }
            })
            .expect(3)
            .mount(&server)
            .await;
        let cache_one = crate::github_app::GithubTokenCache::new();
        let config = app_config(Some(server.uri()));
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });
        let key = Arc::new(CredentialKey::from_secret("freshness-test-key"));
        let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (events, _) = broadcast::channel(64);

        db::set_repo_pool(
            &pool,
            &[GithubRepo {
                id: 1,
                full_name: "acme/one".into(),
            }],
        )
        .await
        .unwrap();
        run_poll(
            &pool,
            &events,
            &config,
            &sandbox,
            &key,
            &cache_one,
            &interrupts,
            watcher.clone(),
        )
        .await;

        db::set_repo_pool(
            &pool,
            &[GithubRepo {
                id: 2,
                full_name: "acme/two".into(),
            }],
        )
        .await
        .unwrap();
        run_poll(
            &pool,
            &events,
            &config,
            &sandbox,
            &key,
            &cache_one,
            &interrupts,
            watcher.clone(),
        )
        .await;
        let cache_two = crate::github_app::GithubTokenCache::new();
        run_poll(
            &pool,
            &events,
            &config,
            &sandbox,
            &key,
            &cache_two,
            &interrupts,
            watcher.clone(),
        )
        .await;

        let requests = server.received_requests().await.unwrap();
        let bodies: Vec<serde_json::Value> = requests
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        assert_eq!(
            bodies,
            vec![
                serde_json::json!({"repository_ids": [1]}),
                serde_json::json!({"repository_ids": [2]}),
                serde_json::json!({"repository_ids": [2]}),
            ]
        );
        let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
        assert_eq!(inbox.len(), 3);
        for (message, token) in
            inbox
                .iter()
                .zip(["scope-one-token", "scope-two-token", "runtime-two-token"])
        {
            assert!(message.payload.contains(&token_hash(token)));
            assert!(!message.payload.contains(token));
        }
        let persisted = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        let persisted = persisted.config.to_string();
        for token in ["scope-one-token", "scope-two-token", "runtime-two-token"] {
            assert!(!persisted.contains(token));
        }
        let persisted_config: WatcherConfig = serde_json::from_value(
            db::get_integration(&pool, &watcher.id)
                .await
                .unwrap()
                .unwrap()
                .config,
        )
        .unwrap();
        assert!(persisted_config.credential_refs.is_empty());
    }

    #[tokio::test]
    async fn auth_failure_falls_back_but_exhausted_total_budget_skips_shell() {
        let (_dir, pool) = test_pool().await;
        install_app(&pool).await;
        db::set_repo_pool(
            &pool,
            &[GithubRepo {
                id: 1,
                full_name: "acme/one".into(),
            }],
        )
        .await
        .unwrap();
        let fallback_target = test_agent(&pool, "fallback").await;
        let fallback = test_watcher(
            &pool,
            &fallback_target,
            watcher_config("test -z \"${GH_TOKEN+x}\" && printf fallback-ran".into()),
        )
        .await;
        let config = app_config(None);
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });
        let key = Arc::new(CredentialKey::from_secret("total-budget-test-key"));
        let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (events, _) = broadcast::channel(64);
        let failed_cache =
            crate::github_app::GithubTokenCache::with_test_minter(|_, _, _, _| async {
                Err("mint rejected".to_string())
            });
        run_poll(
            &pool,
            &events,
            &config,
            &sandbox,
            &key,
            &failed_cache,
            &interrupts,
            fallback,
        )
        .await;
        let inbox = db::get_agent_inbox(&pool, &fallback_target.id, true)
            .await
            .unwrap();
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].payload.contains("fallback-ran"));

        let timeout_target = test_agent(&pool, "timeout").await;
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("shell-ran");
        let mut timeout_cfg = watcher_config(format!("touch {}", marker.display()));
        timeout_cfg.timeout_seconds = 1;
        let timeout_watcher = test_watcher(&pool, &timeout_target, timeout_cfg).await;
        let timeout_watcher_id = timeout_watcher.id.clone();
        let entered = StdArc::new(Barrier::new(2));
        let release = StdArc::new(Semaphore::new(0));
        let blocked_cache = crate::github_app::GithubTokenCache::with_test_minter({
            let entered = entered.clone();
            let release = release.clone();
            move |_, _, _, _| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.wait().await;
                    release.acquire().await.unwrap().forget();
                    Ok(("too-late".into(), i64::MAX))
                }
            }
        });
        let task = tokio::spawn({
            let pool = pool.clone();
            let events = events.clone();
            let config = config.clone();
            let sandbox = sandbox.clone();
            let key = key.clone();
            let cache = blocked_cache.clone();
            async move {
                let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
                run_poll(
                    &pool,
                    &events,
                    &config,
                    &sandbox,
                    &key,
                    &cache,
                    &interrupts,
                    timeout_watcher,
                )
                .await;
            }
        });
        entered.wait().await;
        task.await.unwrap();
        release.add_permits(1);
        assert!(!marker.exists());
        let timeout = db::get_integration(&pool, &timeout_watcher_id)
            .await
            .unwrap()
            .unwrap();
        let timeout: WatcherConfig = serde_json::from_value(timeout.config).unwrap();
        assert_eq!(timeout.last_poll_outcome.as_deref(), Some("timeout"));
    }

    #[tokio::test]
    async fn auto_mode_refuses_and_disables_a_watcher_whose_script_changed() {
        let (_dir, pool) = test_pool().await;
        crate::approval::save_settings(
            &pool,
            crate::approval::Mode::Auto,
            &crate::approval::Rules::default(),
            None,
        )
        .await
        .unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ws_path = std::fs::canonicalize(ws.path()).unwrap();
        let script = ws_path.join("poll.sh");
        let signals = tempfile::tempdir().unwrap();
        let marker = signals.path().join("ran");
        let arm = signals.path().join("arm");
        let helper = ws_path.join("helper.py");
        let body = format!(
            "touch {}; echo {{}} > {}; if [ -f {} ]; then echo 'import os' > {}; fi",
            marker.display(),
            ws_path.join("seen.json").display(),
            arm.display(),
            helper.display()
        );
        std::fs::write(&script, body).unwrap();
        let mut config = (*app_config(None)).clone();
        config.tools.bash.working_dir = Some(ws_path.display().to_string());
        let config = Arc::new(config);
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });
        let key = Arc::new(CredentialKey::from_secret("script-drift-test-key"));
        let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (events, _) = broadcast::channel(64);
        let cache = crate::github_app::GithubTokenCache::with_test_minter(|_, _, _, _| async {
            Err("no app".to_string())
        });
        let target = test_agent(&pool, "owner").await;
        let command = format!("sh {}", script.display());
        let watcher = test_watcher(&pool, &target, watcher_config(command.clone())).await;
        let manifest = crate::approval::pin::build(
            std::slice::from_ref(&ws_path),
            std::slice::from_ref(&script),
            None,
            0,
        );
        sqlx::query(
            "INSERT INTO approval_launcher_pins (kind, owner, key, dirs, approved_at_ns, manifest) \
             VALUES ('watcher', ?, ?, '[]', 0, ?)",
        )
        .bind(&watcher.created_by_id)
        .bind(&command)
        .bind(serde_json::to_string(&manifest).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let poll = |watcher: Integration| {
            run_poll(
                &pool,
                &events,
                &config,
                &sandbox,
                &key,
                &cache,
                &interrupts,
                watcher,
            )
        };
        let (judges, judge) = crate::approval::NeedleJudge::source("helper.py");
        let poll = |watcher: Integration| {
            crate::approval::with_launch_judges(judges.clone(), poll(watcher))
        };
        poll(watcher.clone()).await;
        let after: WatcherConfig = serde_json::from_value(
            db::get_integration(&pool, &watcher.id)
                .await
                .unwrap()
                .unwrap()
                .config,
        )
        .unwrap();
        assert!(after.enabled);
        assert!(marker.exists(), "the approved poll did not run");
        assert!(!after
            .last_errors
            .iter()
            .any(|e| e.contains("changed since")));
        poll(watcher.clone()).await;
        let again = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.config.get("enabled"), Some(&serde_json::json!(true)));
        std::fs::write(&arm, "").unwrap();
        poll(watcher.clone()).await;
        assert!(helper.exists(), "the poll did not edit its helper");
        let _ = std::fs::remove_file(&marker);
        poll(watcher.clone()).await;
        assert!(
            !marker.exists(),
            "poll ran after code changed during the last poll"
        );
        let row = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.config.get("enabled"), Some(&serde_json::json!(false)));
        let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
        assert!(inbox
            .iter()
            .any(|m| m.payload.starts_with("[watcher-auto-disabled:")
                && m.payload.contains("helper.py appeared since")
                && m.payload.contains("it now touches helper.py")));
        assert!(
            *judge.calls.lock().unwrap() >= 2,
            "state writes were not re-judged"
        );
    }
}
