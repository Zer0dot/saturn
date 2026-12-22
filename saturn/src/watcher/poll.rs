//! Poll dispatch: run one due watcher end-to-end — shell `poll_command`
//! mode and the in-process `http_poll` mode.

use super::communication;
use super::credentials::resolve_poll_credentials;
use super::diag::{combine_stdio_for_diag, truncate_for_diag};
use super::outcome::{
    advance_no_target, apply_tight_loop_floor, disable_for_script_drift, handle_error, handle_fire,
    record_ok, summarize_stderr, Delivery, Failure, STDOUT_INLINE_CAP,
};
use crate::api::integrations::{HttpPollConfig, WatcherConfig, WatcherRequest};
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, Integration, SqlitePool};
use crate::events::SystemEvent;
use crate::tools::oneshot::{run_oneshot, OneshotError, OneshotOpts, OneshotOutput};
use crate::tools::sandbox::SandboxPolicy;
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{debug, warn};

/// Owned runtime handles for one poll task; every field is a shared clone.
#[derive(Clone)]
pub(super) struct PollContext {
    pub pool: SqlitePool,
    pub events: broadcast::Sender<SystemEvent>,
    pub config: Arc<Config>,
    pub sandbox: Arc<SandboxPolicy>,
    pub credential_key: Arc<CredentialKey>,
    pub github_token_cache: crate::github_app::GithubTokenCache,
    pub interrupt_map: crate::InterruptMap,
}

/// One poll of one watcher for its resolved target.
pub(super) struct Poll<'a> {
    pub ctx: &'a PollContext,
    pub watcher: &'a Integration,
    pub target: &'a db::Agent,
    pub cfg: &'a WatcherConfig,
    pub workspace: Option<&'a Path>,
    pub now_secs: i64,
}

impl Poll<'_> {
    async fn no_fire(&self, stdout: &[u8], elapsed: Duration, scrub: &[(String, String)]) {
        let output = truncate_for_diag(stdout, scrub);
        record_ok(self, false, &output, elapsed).await;
    }

    /// Run a watcher shell under the bash tool's user, namespace and sandbox.
    async fn shell(
        &self,
        command: &str,
        timeout: Duration,
        extra_env: &[(&str, &str)],
        stdin: Option<&[u8]>,
    ) -> Result<OneshotOutput, OneshotError> {
        let bash = &self.ctx.config.tools.bash;
        let agent_ns =
            crate::tools::agent_ns::try_from_bash_config(bash).map_err(OneshotError::Setup)?;
        run_oneshot(OneshotOpts {
            command,
            timeout,
            working_dir: self.workspace,
            sandbox: &self.ctx.sandbox,
            run_as_user: bash.user.as_deref(),
            agent_ns: agent_ns.as_ref(),
            user_path_additions: &bash.user_path_additions,
            extra_env,
            stdin,
        })
        .await
    }
}

/// Passes an exit-0 run; anything else is a failure led by `prefix`.
fn shell_result(
    id: &str,
    result: Result<OneshotOutput, OneshotError>,
    elapsed: Duration,
    prefix: &str,
    scrub: &[(String, String)],
) -> Result<OneshotOutput, Failure> {
    match result {
        Ok(out) if out.exit_code == 0 => Ok(out),
        Ok(out) => Err(Failure::error(
            summarize_stderr(&out.stderr, out.exit_code, scrub),
            elapsed,
        )
        .with_output(combine_stdio_for_diag(&out.stdout, &out.stderr, scrub))),
        Err(OneshotError::Timeout(d)) => Err(Failure::new(
            format!("{prefix}timeout after {d:?}"),
            "timeout",
            Some(elapsed),
        )),
        Err(e) => {
            warn!(integration_id = %id, error = %e, "watcher: {prefix}spawn/wait error");
            Err(Failure::error(format!("{prefix}spawn: {e}"), elapsed))
        }
    }
}

/// Run one watcher poll end-to-end and record its outcome.
pub(super) async fn run_watcher_poll(ctx: &PollContext, watcher: Integration) {
    let now_secs = chrono::Utc::now().timestamp();
    let cfg: WatcherConfig = match serde_json::from_value(watcher.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            warn!(integration_id = %watcher.id, error = %e, "watcher: config parse failed; cannot poll");
            // Push next_fire_at out so a bad row cannot busy-loop.
            let result = db::update_watcher_after_poll(
                &ctx.pool,
                &watcher.id,
                now_secs + 300,
                None,
                now_secs,
                1,
                &json!([format!("config parse: {e}")]),
                None,
                &db::WatcherPollDiag {
                    outcome: "config_error",
                    output: None,
                    duration_ms: None,
                },
            )
            .await;
            if let Err(error) = result {
                warn!(integration_id = %watcher.id, %error, "watcher: failed to record config-parse error");
            }
            return;
        }
    };
    let mut scrub = Vec::new();
    if let Err(failure) = poll(ctx, &watcher, &cfg, now_secs, &mut scrub).await {
        handle_error(&ctx.pool, &watcher.id, &cfg, now_secs, failure, &scrub).await;
    }
}

/// `scrub` collects every secret that persisted diagnostics must redact.
async fn poll(
    ctx: &PollContext,
    watcher: &Integration,
    cfg: &WatcherConfig,
    now_secs: i64,
    scrub: &mut Vec<(String, String)>,
) -> Result<(), Failure> {
    if let Some(reference) = cfg
        .credential_refs
        .iter()
        .find(|reference| matches!(reference.name.as_str(), "HOME" | "PATH"))
    {
        return Err(Failure::new(
            format!(
                "watcher credential env var '{}' is reserved for Saturn's target shell environment",
                reference.name
            ),
            "credential_error",
            None,
        ));
    }

    let agents = match db::get_agents_for_integration(&ctx.pool, &watcher.id).await {
        Ok(a) => a,
        Err(e) => {
            warn!(integration_id = %watcher.id, error = %e, "watcher: agent lookup failed");
            return Ok(());
        }
    };
    // Never retarget a private chat inbox to a secondary attachment.
    let chat_owner = matches!(
        watcher.config["common_install"]["slug"].as_str(),
        Some("discord" | "slack")
    );
    let Some(target) = agents.iter().find(|a| {
        !matches!(a.status, db::AgentStatus::Terminated)
            && (!chat_owner
                || (watcher.created_by_kind == "agent" && watcher.created_by_id == a.id))
    }) else {
        advance_no_target(&ctx.pool, watcher, cfg, "skipped_no_target").await;
        return Ok(());
    };

    // A missing isolated workspace means the target was never dispatched:
    // defer rather than create it or poll in a phantom location.
    let workspace = if ctx.config.workspace.enabled {
        let dir = PathBuf::from(&ctx.config.workspace.root)
            .join("agents")
            .join(&target.id);
        if !dir.exists() {
            advance_no_target(&ctx.pool, watcher, cfg, "skipped_no_workspace").await;
            return Ok(());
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

    let credentials = resolve_poll_credentials(
        &ctx.pool,
        &ctx.credential_key,
        &watcher.id,
        &cfg.credential_refs,
    )
    .await
    .map_err(|summary| Failure::new(summary, "credential_error", None))?;
    *scrub = credentials.plaintext;
    let p = Poll {
        ctx,
        watcher,
        target,
        cfg,
        workspace: workspace.as_deref(),
        now_secs,
    };
    if let Some(chat) = crate::tools::mcp_catalog::Chat::installed(&watcher.config) {
        super::realtime::run(&p, scrub, chat).await;
        return Ok(());
    }
    match &cfg.http_poll {
        // The request runs in-process so the secret never enters argv or environ.
        Some(hp) => http_poll(&p, hp, scrub, credentials.first_encrypted_digest).await,
        None => shell_poll(&p, scrub).await,
    }
}

async fn shell_poll(p: &Poll<'_>, scrub: &mut Vec<(String, String)>) -> Result<(), Failure> {
    let (ctx, watcher, cfg) = (p.ctx, p.watcher, p.cfg);
    let base = p
        .workspace
        .map(Path::to_path_buf)
        .or_else(|| {
            ctx.config
                .tools
                .bash
                .working_dir
                .as_ref()
                .map(PathBuf::from)
        })
        .or_else(|| std::env::current_dir().ok());
    let launch = crate::approval::Launch {
        pool: &ctx.pool,
        events: Some(&ctx.events),
        native: ctx.config.selfhost.native,
        kind: crate::approval::LaunchKind::Watcher,
        owner: &watcher.created_by_id,
        key: &cfg.poll_command,
        base: base.as_deref(),
        launcher: None,
        judges: None,
        protected: None,
    };
    if let Err(reason) = crate::approval::launch_drift(&launch).await {
        disable_for_script_drift(&ctx.pool, cfg, &watcher.id, p.now_secs, &reason).await;
        return Ok(());
    }

    // One deadline covers inherited auth and the shell; auth failure may still
    // fall back to an unauthenticated shell when budget remains.
    let started = Instant::now();
    let budget = Duration::from_secs(cfg.timeout_seconds.max(1) as u64);
    let deadline = tokio::time::Instant::from_std(started + budget);
    let timed_out = || {
        Failure::new(
            format!("timeout after {budget:?}"),
            "timeout",
            Some(started.elapsed()),
        )
    };
    let github = tokio::time::timeout_at(
        deadline,
        crate::executor::resolve_github_auth(
            &ctx.pool,
            &ctx.credential_key,
            &ctx.config.github,
            &ctx.github_token_cache,
            &p.target.id,
        ),
    )
    .await
    .map_err(|_| timed_out())?;

    let mut env: Vec<(String, String)> = vec![
        ("WATCHER_NAME".to_string(), watcher.title.clone()),
        ("WATCHER_ID".to_string(), watcher.id.clone()),
    ];
    env.extend(scrub.iter().cloned());
    let explicit_names: HashSet<&str> = scrub.iter().map(|(name, _)| name.as_str()).collect();
    // GH_TOKEN and GITHUB_TOKEN are one GitHub CLI precedence group: an explicit
    // value for either must suppress both inherited aliases.
    let explicit_github_token =
        explicit_names.contains("GH_TOKEN") || explicit_names.contains("GITHUB_TOKEN");
    env.extend(
        crate::tools::bash::github_cli_env(github.as_ref())
            .iter()
            .filter(|(key, _)| {
                !explicit_names.contains(*key)
                    && (!matches!(*key, "GH_TOKEN" | "GITHUB_TOKEN") || !explicit_github_token)
            })
            .map(|(key, value)| ((*key).to_string(), value.clone())),
    );
    if let Some(github) = &github {
        scrub.push(("GH_TOKEN".to_string(), github.token.clone()));
    }
    let extra_env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(timed_out());
    }
    let result = p
        .shell(&cfg.poll_command, remaining, &extra_env, None)
        .await;
    let elapsed = started.elapsed();
    let out = shell_result(&watcher.id, result, elapsed, "", scrub)?;
    // Both exit-0 outcomes count toward the continuous-mode rate floor.
    apply_tight_loop_floor(cfg, elapsed).await;
    if out.stdout.is_empty() {
        p.no_fire(&out.stdout, elapsed, scrub).await;
    } else {
        handle_fire(p, out.stdout, elapsed, scrub, None).await;
    }
    Ok(())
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
/// placeholders. The output lives only on the request stack frame.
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
            out = out.replace(&["{{", k, "}}"].concat(), &val);
        }
    }
    out
}

/// One templated credentialed request through the shared SSRF/no-redirect
/// chokepoint; `item` carries an ack item's fields.
async fn perform_watcher_request(
    req: &WatcherRequest,
    credential: Option<&str>,
    cursor: &str,
    item: Option<&serde_json::Value>,
    timeout: Duration,
    grants: &crate::tools::ssrf_guard::HostGrants,
) -> Result<(u16, String), String> {
    let render = |template: &str| render_request_template(template, credential, cursor, item);
    let headers: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), render(v)))
        .collect();
    // The credential is already inline, so no header auth; Content-Type, if
    // any, comes from the request's own headers.
    crate::tools::http_integration::send_guarded_request(
        &render(&req.url),
        &req.method,
        crate::credentials::AuthKind::None,
        None,
        &headers,
        req.body.as_deref().map(render),
        false,
        timeout,
        grants,
    )
    .await
}

/// Credentialed fetch in-process → non-credentialed `post_process` shell
/// (response on stdin) → persist cursor → credentialed acks → fire/advance.
async fn http_poll(
    p: &Poll<'_>,
    hp: &HttpPollConfig,
    credentials: &[(String, String)],
    digest: Option<[u8; 32]>,
) -> Result<(), Failure> {
    let (pool, watcher, cfg) = (&p.ctx.pool, p.watcher, p.cfg);
    // The single credential maps to `{{$credential}}`; None for an open URL.
    let credential = credentials.first().map(|(_, v)| v.as_str());
    let cursor = hp.cursor.clone().unwrap_or_default();
    let typed = communication::is_typed(watcher, cfg, hp);
    if typed && !communication::valid_request(credential, &cursor) {
        return Err(Failure::new(
            "Invalid catalog poll credential or cursor",
            "credential_error",
            None,
        ));
    }
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1) as u64);
    let started = Instant::now();
    // Unattended polls use the owning agent's grants, so an unapproved private
    // host stays blocked here too.
    let grants = crate::tools::ssrf_guard::agent_host_grants(pool, &p.target.id).await;

    let response = if typed {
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
    let (status, resp_body) = response
        .map_err(|e| Failure::error(format!("http_poll request failed: {e}"), started.elapsed()))?;
    if !(200..300).contains(&status) {
        return Err(Failure::error(
            format!("http_poll upstream returned HTTP {status}"),
            started.elapsed(),
        )
        .with_output(truncate_for_diag(resp_body.as_bytes(), credentials)));
    }

    let observed_at = chrono::Utc::now().timestamp();
    let updates = if typed {
        match communication::parse(status, &resp_body, &cursor) {
            Some(updates) if updates.next_cursor().is_some() => Some(updates),
            Some(_) => {
                let elapsed = started.elapsed();
                apply_tight_loop_floor(cfg, elapsed).await;
                p.no_fire(b"", elapsed, credentials).await;
                return Ok(());
            }
            None => {
                return Err(Failure::error(
                    "Invalid catalog poll response",
                    started.elapsed(),
                ))
            }
        }
    } else {
        None
    };

    // post_process gets the body on stdin and no credential in its env.
    let extra_env = [
        ("WATCHER_NAME", watcher.title.as_str()),
        ("WATCHER_ID", watcher.id.as_str()),
    ];
    let stdin = Some(resp_body.as_bytes());
    let pp = p.shell(&hp.post_process, timeout, &extra_env, stdin).await;
    let elapsed = started.elapsed();
    let pp_out = shell_result(&watcher.id, pp, elapsed, "post_process ", credentials)?;

    let mut result: PostProcessResult = if pp_out.stdout.iter().all(u8::is_ascii_whitespace) {
        PostProcessResult::default()
    } else {
        serde_json::from_slice(&pp_out.stdout).map_err(|e| {
            Failure::error(
                format!("post_process did not emit valid JSON: {e}"),
                elapsed,
            )
            .with_output(truncate_for_diag(&pp_out.stdout, credentials))
        })?
    };

    let delivery =
        if p.target.id == watcher.created_by_id && cfg.on_fire_message.contains("{stdout}") {
            match (&updates, &result.fire, digest) {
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
    if typed {
        if let Some(next_cursor) = updates
            .as_ref()
            .filter(|_| delivery.is_none())
            .and_then(|updates| updates.next_cursor())
        {
            match db::advance_communication_poll_cursor(pool, &watcher.id, &cursor, next_cursor)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return Err(Failure::error(
                        "catalog poll cursor changed before delivery",
                        elapsed,
                    ))
                }
                Err(error) => {
                    warn!(integration_id = %watcher.id, %error, "watcher: failed to advance catalog cursor");
                    return Err(Failure::error(
                        "Failed to persist catalog poll cursor",
                        elapsed,
                    ));
                }
            }
        }
    } else if let Some(new_cursor) = result.cursor.as_deref() {
        if hp.cursor.as_deref() != Some(new_cursor) {
            if let Err(e) = db::set_watcher_poll_cursor(pool, &watcher.id, new_cursor).await {
                warn!(integration_id = %watcher.id, error = %e, "watcher: failed to persist http_poll cursor");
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
    match result.fire.filter(|fire| !fire.is_empty()) {
        Some(fire) => {
            let fired = handle_fire(
                p,
                fire.into_bytes(),
                elapsed,
                credentials,
                delivery.as_ref().map(Delivery::Reply),
            )
            .await;
            if fired && delivery.is_some() {
                acknowledge().await;
            }
        }
        None => p.no_fire(&pp_out.stdout, elapsed, credentials).await,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::GithubRepo;
    use crate::github_app::GithubTokenCache;
    use crate::watcher::fixtures;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use tokio::sync::{Barrier, Semaphore};
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn native_watcher_shell_runs_in_its_workspace_with_scrubbed_env() {
        let canary = "SATURN_NATIVE_WATCHER_CANARY";
        unsafe { std::env::set_var(canary, "leaked") };
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let rig = Rig::new().await;
        let target = crate::test_support::agent(&rig.pool, "target").await;
        let watcher = rig
            .watcher(&target, &target, watcher_config("".into()))
            .await;
        let poll = Poll {
            ctx: &rig.ctx(Arc::default(), GithubTokenCache::new()),
            watcher: &watcher,
            target: &target,
            cfg: &rig.config(&watcher.id).await,
            workspace: Some(&ws),
            now_secs: 0,
        };
        let command =
            format!("pwd -P; printenv {canary} || echo scrubbed; [[ -n $WATCH ]] && echo $WATCH");
        let out = poll
            .shell(&command, Duration::from_secs(10), &[("WATCH", "on")], None)
            .await
            .expect("native watcher shell runs");
        unsafe { std::env::remove_var(canary) };
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{}\nscrubbed\non\n", ws.display())
        );
    }

    struct Rig {
        _dir: tempfile::TempDir,
        pool: SqlitePool,
    }

    impl Rig {
        async fn new() -> Self {
            let (_dir, pool) = fixtures::file_pool().await;
            Self { _dir, pool }
        }

        async fn with_app() -> Self {
            let rig = Self::new().await;
            db::save_github_installation(
                &rig.pool,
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
            rig
        }

        async fn repo_pool(&self, id: i64, name: &str) {
            db::set_repo_pool(&self.pool, &[repo(id, name)])
                .await
                .unwrap();
        }

        /// A watcher created by `creator` and attached to `target`.
        async fn watcher(
            &self,
            creator: &db::Agent,
            target: &db::Agent,
            cfg: Value,
        ) -> Integration {
            fixtures::attached_watcher(&self.pool, &creator.id, &target.id, &cfg).await
        }

        fn ctx(&self, config: Arc<Config>, cache: GithubTokenCache) -> PollContext {
            PollContext {
                pool: self.pool.clone(),
                events: broadcast::channel(64).0,
                config,
                sandbox: Arc::new(SandboxPolicy {
                    enabled: false,
                    allowed_roots: vec![],
                }),
                credential_key: Arc::new(CredentialKey::from_secret("watcher-poll-test-key")),
                github_token_cache: cache,
                interrupt_map: Default::default(),
            }
        }

        async fn config(&self, id: &str) -> WatcherConfig {
            let row = db::get_integration(&self.pool, id).await.unwrap().unwrap();
            serde_json::from_value(row.config).unwrap()
        }

        async fn inbox(&self, agent: &db::Agent) -> Vec<db::Message> {
            db::get_agent_inbox(&self.pool, &agent.id, true)
                .await
                .unwrap()
        }
    }

    fn repo(id: i64, name: &str) -> GithubRepo {
        GithubRepo {
            id,
            full_name: name.into(),
        }
    }

    fn watcher_config(command: String) -> Value {
        json!({
            "poll_command": command,
            "interval_seconds": 30,
            "on_fire_message": "result={stdout}",
            "timeout_seconds": 5,
            "persistent": true,
            "enabled": true,
            "last_errors_version": 1,
        })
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

    #[tokio::test]
    async fn selected_attached_target_controls_app_scope_and_delivery() {
        let rig = Rig::with_app().await;
        let creator = crate::test_support::agent(&rig.pool, "creator").await;
        let target = crate::test_support::agent(&rig.pool, "target").await;
        rig.repo_pool(10, "acme/base").await;
        db::add_agent_repo_extra(&rig.pool, &creator.id, &repo(11, "acme/creator"))
            .await
            .unwrap();
        db::add_agent_repo_extra(&rig.pool, &target.id, &repo(22, "acme/target"))
            .await
            .unwrap();
        let cfg = watcher_config("printf %s \"$GH_TOKEN\"".into());
        let watcher = rig.watcher(&creator, &target, cfg).await;
        assert_ne!(watcher.created_by_id, target.id);
        assert_eq!(
            db::get_agents_for_integration(&rig.pool, &watcher.id)
                .await
                .unwrap()
                .iter()
                .map(|agent| agent.id.as_str())
                .collect::<Vec<_>>(),
            vec![target.id.as_str()],
            "the sole live attachment is the selected target, independent of row order"
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/77/access_tokens"))
            .and(body_json(json!({"repository_ids": [10, 22]})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "token": "target-token",
                "expires_at": "2099-01-01T00:00:00Z"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = rig.ctx(app_config(Some(server.uri())), GithubTokenCache::new());
        run_watcher_poll(&ctx, watcher).await;

        assert!(
            rig.inbox(&creator).await.is_empty(),
            "creator must not receive the fire"
        );
        let target_inbox = rig.inbox(&target).await;
        assert_eq!(target_inbox.len(), 1);
        assert!(target_inbox[0].payload.contains("target-token"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[0].body).unwrap(),
            json!({"repository_ids": [10, 22]}),
            "scope must come from the selected attached target, not the creator"
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn later_poll_and_new_runtime_resolve_fresh_scope_without_persistence() {
        let rig = Rig::with_app().await;
        let agent = crate::test_support::agent(&rig.pool, "target").await;
        let cfg = watcher_config("printf %s \"$GH_TOKEN\" | sha256sum | cut -d' ' -f1".into());
        let watcher = rig.watcher(&agent, &agent, cfg).await;
        let tokens = ["scope-one-token", "scope-two-token", "runtime-two-token"];
        let server = MockServer::start().await;
        let response_number = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/app/installations/77/access_tokens"))
            .respond_with(move |_: &wiremock::Request| {
                let index = response_number.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ResponseTemplate::new(201).set_body_json(json!({
                    "token": tokens[index],
                    "expires_at": "2099-01-01T00:00:00Z"
                }))
            })
            .expect(3)
            .mount(&server)
            .await;
        let config = app_config(Some(server.uri()));
        let runtime_one = rig.ctx(config.clone(), GithubTokenCache::new());

        rig.repo_pool(1, "acme/one").await;
        run_watcher_poll(&runtime_one, watcher.clone()).await;
        rig.repo_pool(2, "acme/two").await;
        run_watcher_poll(&runtime_one, watcher.clone()).await;
        let runtime_two = rig.ctx(config, GithubTokenCache::new());
        run_watcher_poll(&runtime_two, watcher.clone()).await;

        let requests = server.received_requests().await.unwrap();
        let bodies: Vec<Value> = requests
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        assert_eq!(
            bodies,
            vec![
                json!({"repository_ids": [1]}),
                json!({"repository_ids": [2]}),
                json!({"repository_ids": [2]}),
            ]
        );
        let inbox = rig.inbox(&agent).await;
        assert_eq!(inbox.len(), 3);
        for (message, token) in inbox.iter().zip(tokens) {
            let token_hash = format!("{:x}", Sha256::digest(token.as_bytes()));
            assert!(message.payload.contains(&token_hash));
            assert!(!message.payload.contains(token));
        }
        let persisted = db::get_integration(&rig.pool, &watcher.id)
            .await
            .unwrap()
            .unwrap()
            .config;
        for token in tokens {
            assert!(!persisted.to_string().contains(token));
        }
        assert!(rig.config(&watcher.id).await.credential_refs.is_empty());
    }

    #[tokio::test]
    async fn auth_failure_falls_back_but_exhausted_total_budget_skips_shell() {
        let rig = Rig::with_app().await;
        rig.repo_pool(1, "acme/one").await;
        let config = app_config(None);
        let fallback_target = crate::test_support::agent(&rig.pool, "fallback").await;
        let cfg = watcher_config("test -z \"${GH_TOKEN+x}\" && printf fallback-ran".into());
        let fallback = rig.watcher(&fallback_target, &fallback_target, cfg).await;
        let failed_cache = GithubTokenCache::with_test_minter(|_, _, _, _| async {
            Err("mint rejected".to_string())
        });
        run_watcher_poll(&rig.ctx(config.clone(), failed_cache), fallback).await;
        let inbox = rig.inbox(&fallback_target).await;
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].payload.contains("fallback-ran"));

        let timeout_target = crate::test_support::agent(&rig.pool, "timeout").await;
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("shell-ran");
        let mut cfg = watcher_config(format!("touch {}", marker.display()));
        cfg["timeout_seconds"] = json!(1);
        let timeout_watcher = rig.watcher(&timeout_target, &timeout_target, cfg).await;
        let timeout_watcher_id = timeout_watcher.id.clone();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Semaphore::new(0));
        let blocked_cache = GithubTokenCache::with_test_minter({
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
        let ctx = rig.ctx(config, blocked_cache);
        let task = tokio::spawn(async move { run_watcher_poll(&ctx, timeout_watcher).await });
        entered.wait().await;
        task.await.unwrap();
        release.add_permits(1);
        assert!(!marker.exists());
        let timeout = rig.config(&timeout_watcher_id).await;
        assert_eq!(timeout.last_poll_outcome.as_deref(), Some("timeout"));
    }

    #[tokio::test]
    async fn auto_mode_refuses_and_disables_a_watcher_whose_script_changed() {
        let rig = Rig::new().await;
        crate::approval::save_settings(
            &rig.pool,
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
        let cache =
            GithubTokenCache::with_test_minter(|_, _, _, _| async { Err("no app".to_string()) });
        let ctx = rig.ctx(Arc::new(config), cache);
        let target = crate::test_support::agent(&rig.pool, "owner").await;
        let command = format!("sh {}", script.display());
        let watcher = rig
            .watcher(&target, &target, watcher_config(command.clone()))
            .await;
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
        .execute(&rig.pool)
        .await
        .unwrap();
        let (judges, judge) = crate::approval::NeedleJudge::source("helper.py");
        let poll = || {
            crate::approval::with_launch_judges(
                judges.clone(),
                run_watcher_poll(&ctx, watcher.clone()),
            )
        };
        poll().await;
        let after = rig.config(&watcher.id).await;
        assert!(after.enabled);
        assert!(marker.exists(), "the approved poll did not run");
        assert!(!after
            .last_errors
            .iter()
            .any(|e| e.contains("changed since")));
        poll().await;
        let again = db::get_integration(&rig.pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.config.get("enabled"), Some(&json!(true)));
        std::fs::write(&arm, "").unwrap();
        poll().await;
        assert!(helper.exists(), "the poll did not edit its helper");
        let _ = std::fs::remove_file(&marker);
        poll().await;
        assert!(
            !marker.exists(),
            "poll ran after code changed during the last poll"
        );
        let row = db::get_integration(&rig.pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.config.get("enabled"), Some(&json!(false)));
        assert!(rig.inbox(&target).await.iter().any(|m| m
            .payload
            .starts_with("[watcher-auto-disabled:")
            && m.payload.contains("helper.py appeared since")
            && m.payload.contains("it now touches helper.py")));
        assert!(
            *judge.calls.lock().unwrap() >= 2,
            "state writes were not re-judged"
        );
    }

    #[test]
    fn spawn_failure_names_its_step() {
        let elapsed = Duration::from_millis(7);
        for prefix in ["", "post_process "] {
            let result = Err(OneshotError::Setup("no user".into()));
            assert_eq!(
                shell_result("w", result, elapsed, prefix, &[]).err(),
                Some(Failure::error(
                    format!("{prefix}spawn: Target shell setup failed: no user"),
                    elapsed
                ))
            );
        }
    }

    #[tokio::test]
    async fn unparseable_config_is_recorded_and_deferred() {
        let rig = Rig::new().await;
        let agent = crate::test_support::agent(&rig.pool, "target").await;
        let watcher = rig.watcher(&agent, &agent, json!({"enabled": true})).await;
        let ctx = rig.ctx(Arc::default(), GithubTokenCache::new());
        let before = chrono::Utc::now().timestamp();
        run_watcher_poll(&ctx, watcher.clone()).await;
        let row = db::get_integration(&rig.pool, &watcher.id).await.unwrap();
        let row = row.unwrap();
        assert!(row.next_fire_at.unwrap() >= before + 300);
        assert_eq!(row.config["consecutive_errors"], 1);
        assert_eq!(row.config["last_poll_outcome"], "config_error");
        assert_eq!(
            row.config["last_errors"],
            json!(["config parse: missing field `poll_command`"])
        );
        assert_eq!(row.config["enabled"], true);
    }

    #[test]
    fn failed_steps_persist_summary_outcome_duration_and_scrubbed_output() {
        crate::tools::mcp_catalog::with_local_http(async {
            const TOKEN: &str = "watcher-secret-token-123";
            const REDACTED: &str = "[REDACTED:MY_TOKEN]";
            let server = MockServer::start().await;
            for (route, status) in [("/denied", 500), ("/ok", 200)] {
                Mock::given(method("GET"))
                    .and(path(route))
                    .respond_with(
                        ResponseTemplate::new(status).set_body_string(format!("body {TOKEN}")),
                    )
                    .mount(&server)
                    .await;
            }
            let rig = Rig::new().await;
            let mut config = Config::default();
            config.workspace.enabled = false;
            let ctx = rig.ctx(Arc::new(config), GithubTokenCache::new());
            let owner = db::create_user(&rig.pool, "owner").await.unwrap();
            let blob = crate::credentials::encrypt(&ctx.credential_key, TOKEN);
            let credential = db::create_credential(&rig.pool, &owner.id, "tok", blob)
                .await
                .unwrap();
            let refs = json!([{
                "name": "MY_TOKEN",
                "source_credential_id": credential.id,
                "source_credential_name": "tok",
            }]);
            let shell = |command: &str, timeout: u64| {
                let mut cfg = watcher_config(command.into());
                cfg["timeout_seconds"] = json!(timeout);
                cfg["credential_refs"] = refs.clone();
                cfg
            };
            let http = |url: String, post_process: &str, timeout: u64| {
                let mut cfg = shell("", timeout);
                cfg["http_poll"] = json!({
                    "request": {"url": url, "method": "GET"},
                    "post_process": post_process,
                });
                cfg
            };
            let ok = format!("{}/ok", server.uri());
            let stdio = format!("--- stdout ---\npartial\n\n--- stderr ---\nbody {REDACTED}");
            let mut reserved = shell("true", 5);
            reserved["credential_refs"][0]["name"] = json!("HOME");
            let mut typed = http(
                crate::tools::mcp_catalog::TELEGRAM_GET_UPDATES.into(),
                "true",
                5,
            );
            typed["catalog_origin"] = json!({"slug": "telegram", "watcher_delivery_version": 1});
            typed["credential_refs"][0]["name"] = json!("TELEGRAM_BOT_TOKEN");
            typed["credential_refs"][0]["source_credential_name"] =
                json!("watcher:{id}:TELEGRAM_BOT_TOKEN");
            let rows = [
                (
                    reserved,
                    "watcher credential env var 'HOME' is reserved for Saturn's target shell environment"
                        .to_string(),
                    "credential_error",
                    None,
                    false,
                ),
                (
                    shell("echo partial; printf 'body %s' \"$MY_TOKEN\" >&2; exit 4", 5),
                    format!("exit 4: body {REDACTED}"),
                    "error",
                    Some(stdio.clone()),
                    true,
                ),
                (shell("sleep 5", 1), "timeout after ".into(), "timeout", None, true),
                (
                    http(format!("{}/denied", server.uri()), "true", 5),
                    "http_poll upstream returned HTTP 500".into(),
                    "error",
                    Some(format!("body {REDACTED}")),
                    true,
                ),
                (
                    http("http://127.0.0.1:1/".into(), "true", 5),
                    "http_poll request failed: ".into(),
                    "error",
                    None,
                    true,
                ),
                (
                    http(ok.clone(), "cat >&2; echo partial; exit 3", 5),
                    format!("exit 3: body {REDACTED}"),
                    "error",
                    Some(stdio.clone()),
                    true,
                ),
                (
                    http(ok.clone(), "sleep 5", 1),
                    "post_process timeout after 1s".into(),
                    "timeout",
                    None,
                    true,
                ),
                (
                    http(ok.clone(), "echo not-json", 5),
                    "post_process did not emit valid JSON: ".into(),
                    "error",
                    Some("not-json\n".into()),
                    true,
                ),
                (
                    typed,
                    "Invalid catalog poll credential or cursor".into(),
                    "credential_error",
                    None,
                    false,
                ),
            ];
            for (cfg, summary, outcome, output, timed) in rows {
                let agent = crate::test_support::agent(&rig.pool, &summary).await;
                let created = rig.watcher(&agent, &agent, cfg).await;
                let bound = created.config.to_string().replace("{id}", &created.id);
                sqlx::query("UPDATE integrations SET config = ? WHERE id = ?")
                    .bind(bound)
                    .bind(&created.id)
                    .execute(&rig.pool)
                    .await
                    .unwrap();
                let watcher = db::get_integration(&rig.pool, &created.id)
                    .await
                    .unwrap()
                    .unwrap();
                run_watcher_poll(&ctx, watcher.clone()).await;
                let after = rig.config(&watcher.id).await;
                assert!(
                    after.last_errors[0].starts_with(&summary),
                    "{summary}: {:?}",
                    after.last_errors
                );
                assert_eq!(
                    after.last_poll_outcome.as_deref(),
                    Some(outcome),
                    "{summary}"
                );
                assert_eq!(after.last_poll_duration_ms.is_some(), timed, "{summary}");
                assert_eq!(after.last_poll_output, output, "{summary}");
                let row = db::get_integration(&rig.pool, &watcher.id).await.unwrap();
                assert!(
                    !row.unwrap().config.to_string().contains(TOKEN),
                    "{summary}"
                );
            }
        });
    }
}
