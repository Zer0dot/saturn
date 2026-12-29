//! Poll-outcome handling: fire side effects, error accounting (backoff +
//! auto-disable), and the next-fire-at policy helpers.

use super::diag;
use super::poll::Poll;
use crate::api::integrations::WatcherConfig;
use crate::db::{self, Integration, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use chrono::TimeZone;
use serde_json::json;
use std::time::Duration;
use tracing::{info, warn};

/// Stdout head inlined on fire; the full payload goes to the overflow file.
/// Must stay well under the executor's 30K tool-response cap.
pub(super) const STDOUT_INLINE_CAP: usize = 4096;

const STDERR_ENTRY_CAP: usize = 4096;

/// `last_errors` ring size; unlike `consecutive_errors` it survives success.
const LAST_ERRORS_RING_CAP: usize = 5;

/// Older `last_errors` were stored raw and may hold secrets: purge, never carry.
const SCRUBBED_LAST_ERRORS_VERSION: u8 = 1;

pub(super) fn preserved_last_errors(cfg: &WatcherConfig) -> Vec<String> {
    if cfg.last_errors_version >= SCRUBBED_LAST_ERRORS_VERSION {
        cfg.last_errors.clone()
    } else {
        Vec::new()
    }
}

/// Consecutive errors before `enabled=false` and a `[watcher-auto-disabled:...]`
/// notice, whose prefix the prompt's trigger rule skips.
const AUTO_DISABLE_THRESHOLD: u32 = 20;

/// Continuous mode (`interval_seconds=0`) waits this long after a faster run,
/// so a poll that fails fast cannot reissue hundreds of times a second.
const TIGHT_LOOP_FLOOR: Duration = Duration::from_millis(100);

/// Error backoff ceiling, so an agent is never locked out longer than this.
const ERROR_BACKOFF_CAP_SECS: u32 = 300;

/// Caps N before `2^N` so the shift cannot overflow u32.
const BACKOFF_N_CAP: u32 = 16;

pub(super) enum Delivery<'a> {
    Reply(&'a db::CommunicationReplyDelivery),
    Chat { previous: &'a str, next: &'a str },
}

/// A failed poll step, recorded by `handle_error`.
#[derive(Debug, PartialEq)]
pub(super) struct Failure {
    summary: String,
    outcome: &'static str,
    output: Option<String>,
    duration_ms: Option<i64>,
}

impl Failure {
    pub(super) fn new(
        summary: impl Into<String>,
        outcome: &'static str,
        elapsed: Option<Duration>,
    ) -> Self {
        Self {
            summary: summary.into(),
            outcome,
            output: None,
            duration_ms: elapsed.map(|elapsed| elapsed.as_millis() as i64),
        }
    }

    pub(super) fn error(summary: impl Into<String>, elapsed: Duration) -> Self {
        Self::new(summary, "error", Some(elapsed))
    }

    /// `output` must already be scrubbed.
    pub(super) fn with_output(mut self, output: String) -> Self {
        self.output = Some(output);
        self
    }
}

pub(super) async fn handle_fire(
    p: &Poll<'_>,
    stdout: Vec<u8>,
    elapsed: Duration,
    credentials: &[(String, String)],
    delivery: Option<Delivery<'_>>,
) -> bool {
    let (pool, watcher, target, cfg) = (&p.ctx.pool, p.watcher, p.target, p.cfg);
    let now_secs = p.now_secs;
    // Only diagnostics and public payloads are scrubbed; the agent-facing
    // trigger and overflow file carry the agent's own data verbatim.
    let truncated_for_diag = diag::truncate_for_diag(&stdout, credentials);

    // Best-effort: a failed overflow write logs but still fires.
    let mut overflow_path = None;
    if let Some(ws) = p.workspace {
        let _guard = crate::workspace::lock_agent_workspace(&target.id).await;
        let live = matches!(db::get_agent(pool, &target.id).await,
            Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated);
        if live {
            let watcher_dir = ws.join(".watcher");
            let path = watcher_dir.join(format!("{}.last_output", watcher.id));
            let write_path = path.clone();
            let full_stdout = stdout.clone();
            let written =
                crate::tools::agent_fs::with_agent_fs_config(&p.ctx.config.tools.bash, move || {
                    std::fs::create_dir_all(&watcher_dir)?;
                    std::fs::write(write_path, full_stdout)
                })
                .await;
            match written {
                Ok(Ok(())) => {
                    let (owner, key) = (&watcher.created_by_id, &cfg.poll_command);
                    crate::approval::note_watcher_output(pool, owner, key, &path, &stdout).await;
                    overflow_path = Some(path.to_string_lossy().into_owned());
                }
                Ok(Err(error)) => {
                    warn!(integration_id = %watcher.id, %error, "watcher overflow file write failed")
                }
                Err(error) => {
                    warn!(integration_id = %watcher.id, %error, "watcher overflow isolation failed")
                }
            }
        }
    }

    let timestamp = chrono::Utc
        .timestamp_opt(now_secs, 0)
        .single()
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| now_secs.to_string());
    let overflow = overflow_path.as_deref();
    let render = |stdout: String| {
        render_on_fire_template(
            &cfg.on_fire_message,
            &truncate_fire_inline(stdout, overflow),
            &timestamp,
            &watcher.title,
            &watcher.id,
            overflow,
        )
    };
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let public_body = diag::scrub_credentials_str(
        &render(diag::scrub_credentials_str(&stdout, credentials)),
        credentials,
    );
    let body = render(stdout);
    // The prefix lets the trigger rule see the fire even if the template omits it.
    let prefix = events::build_trigger_prefix(&watcher.kind, &watcher.id);
    let payload = format!("{prefix}{body}");
    let public_payload = format!("{prefix}{public_body}");
    let preview = crate::util::truncate(&public_payload, 80);

    // Delivery edits apply to the next fire, even if its long poll was already
    // running. Refresh only delivery flags: the captured command, credentials,
    // templates and payload remain bound to the poll that actually ran.
    let (persistent, priority) = match db::get_integration(pool, &watcher.id).await {
        Ok(Some(current)) if current.kind == "watcher" => {
            match serde_json::from_value::<WatcherConfig>(current.config) {
                Ok(current) if !current.priority || current.persistent => {
                    (current.persistent, current.priority)
                }
                _ => {
                    warn!(integration_id = %watcher.id, "watcher: invalid current delivery configuration");
                    return false;
                }
            }
        }
        Ok(_) => return false,
        Err(error) => {
            warn!(integration_id = %watcher.id, %error, "watcher: delivery configuration unavailable");
            return false;
        }
    };
    if matches!(delivery, Some(Delivery::Chat { .. })) && persistent != cfg.persistent {
        return false; // reconnect with a consistent cursor commit policy
    }
    let mut delivered = false;
    if persistent {
        let urgency = if priority {
            db::Urgency::Priority
        } else {
            db::Urgency::Normal
        };
        // Signal BEFORE enqueue so the dispatcher cannot install a fresh turn
        // channel and then interrupt it.
        if priority {
            crate::interrupt::signal(
                &p.ctx.interrupt_map,
                &target.id,
                crate::interrupt::InterruptCause::PriorityMessage,
            );
        }
        let enqueued = match delivery {
            Some(Delivery::Reply(delivery)) => {
                db::enqueue_communication_reply_message(
                    pool,
                    &watcher.id,
                    &target.id,
                    urgency,
                    &payload,
                    delivery,
                )
                .await
            }
            Some(Delivery::Chat { previous, next }) => {
                db::enqueue_chat_message(
                    pool,
                    &watcher.id,
                    &target.id,
                    urgency,
                    &payload,
                    previous,
                    next,
                )
                .await
            }
            None => db::create_message(
                pool,
                db::NewMessage {
                    msg_type: MessageType::System,
                    urgency,
                    ..db::NewMessage::new(&MessageSender::System, &target.id, &payload)
                },
            )
            .await
            .map(Some),
        };
        match enqueued {
            Ok(Some(msg)) => {
                delivered = true;
                events::emit_message_sent_with_payload(&p.ctx.events, &msg, public_payload);
                emit_fired(p, &target.id, preview);
                info!(integration_id = %watcher.id, agent_id = %target.id, "watcher: fired");
            }
            Ok(None) => {}
            Err(error) => warn!(integration_id = %watcher.id, target_id = %target.id, %error,
                "watcher: failed to enqueue trigger message"),
        }
    } else {
        if let Some(Delivery::Reply(delivery)) = delivery {
            match db::advance_communication_poll_cursor(
                pool,
                &watcher.id,
                &delivery.previous_cursor,
                &delivery.next_cursor,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => return false,
                Err(error) => {
                    warn!(integration_id = %watcher.id, %error, "watcher: failed to advance catalog cursor");
                    return false;
                }
            }
        }
        // Long polls widen the fire window: a target terminated mid-poll gets
        // no fork turn, but state still advances.
        match db::get_agent(pool, &target.id).await {
            Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated => {}
            other => {
                if let Err(error) = other {
                    warn!(integration_id = %watcher.id, target_id = %target.id, %error,
                        "watcher: target recheck failed; skipping ephemeral fire");
                } else {
                    info!(integration_id = %watcher.id, target_id = %target.id,
                        "watcher: target terminated or deleted mid-poll; skipping ephemeral fire");
                }
                record_ok(p, true, &truncated_for_diag, elapsed).await;
                return false;
            }
        }
        let fork = crate::trigger_fork::spawn_trigger_fork(
            crate::trigger_fork::TriggerForkContext {
                pool,
                events: &p.ctx.events,
                interrupt_map: &p.ctx.interrupt_map,
                workspace: &p.ctx.config.workspace,
            },
            watcher,
            &body,
            &public_body,
            target,
        )
        .await;
        match fork {
            Ok(fork_id) => {
                delivered = true;
                // Mirrors the scheduler's ephemeral path: agent_id names the fork.
                emit_fired(p, &fork_id, preview);
                info!(integration_id = %watcher.id, agent_id = %target.id, %fork_id,
                    "watcher: fired (ephemeral fork)");
            }
            Err(error) => warn!(integration_id = %watcher.id, target_id = %target.id, %error,
                "watcher: failed to spawn ephemeral fork for fire"),
        }
    }
    record_ok(p, true, &truncated_for_diag, elapsed).await;
    delivered
}

fn emit_fired(p: &Poll<'_>, agent_id: &str, message_preview: String) {
    events::emit(
        &p.ctx.events,
        SystemEvent::TriggerFired {
            integration_id: p.watcher.id.clone(),
            agent_id: agent_id.to_owned(),
            kind: p.watcher.kind.clone(),
            at: p.now_secs,
            message_preview,
        },
    );
}

/// Records a successful poll: errors reset, `last_errors` kept across streaks.
/// A failed post-fire write lets the next tick re-fire; a duplicate alert is
/// the cheaper failure than a retry cascade.
pub(super) async fn record_ok(p: &Poll<'_>, fired: bool, output: &str, elapsed: Duration) {
    let result = db::update_watcher_after_poll(
        &p.ctx.pool,
        &p.watcher.id,
        compute_next_no_fire(p.cfg, p.now_secs),
        fired.then_some(p.now_secs),
        p.now_secs,
        0,
        &json!(preserved_last_errors(p.cfg)),
        None,
        &db::WatcherPollDiag {
            outcome: if fired { "fired" } else { "no_fire" },
            output: Some(output),
            duration_ms: Some(elapsed.as_millis() as i64),
        },
    )
    .await;
    if let Err(error) = result {
        let message = if fired {
            "watcher: post-fire DB UPDATE failed; next tick may re-fire (duplicate alert)"
        } else {
            "watcher: failed to record poll outcome"
        };
        warn!(integration_id = %p.watcher.id, %error, "{message}");
    }
}

fn truncate_fire_inline(stdout: String, overflow_path: Option<&str>) -> String {
    if stdout.len() <= STDOUT_INLINE_CAP {
        return stdout;
    }
    // `truncate` ends the head with `…`.
    let head = crate::util::truncate(&stdout, STDOUT_INLINE_CAP);
    match overflow_path {
        Some(path) => format!(
            "{}\n[stdout truncated to {}B inline. Full payload at {} — call \
             `read_file` if you need the rest.]",
            head, STDOUT_INLINE_CAP, path
        ),
        None => format!(
            "{}\n[stdout truncated to {}B inline; overflow file unavailable \
             (no per-agent workspace).]",
            head, STDOUT_INLINE_CAP
        ),
    }
}

/// Substitutes the `on_fire_message` placeholders; unknown ones pass through
/// verbatim. The caller prepends `[trigger:watcher:<id>]`.
fn render_on_fire_template(
    template: &str,
    stdout: &str,
    timestamp: &str,
    watcher_name: &str,
    watcher_id: &str,
    overflow_path: Option<&str>,
) -> String {
    let overflow = overflow_path.unwrap_or("<no overflow file>");
    let mut rendered = String::new();
    for part in template.split_inclusive('}') {
        if let Some(start) = part.rfind('{') {
            let value = match &part[start..] {
                "{stdout}" => stdout,
                "{timestamp}" => timestamp,
                "{watcher_name}" => watcher_name,
                "{watcher_id}" => watcher_id,
                "{overflow_path}" => overflow,
                other => other,
            };
            rendered.push_str(&part[..start]);
            rendered.push_str(value);
        } else {
            rendered.push_str(part);
        }
    }
    rendered
}

pub(super) async fn handle_error(
    pool: &SqlitePool,
    integration_id: &str,
    cfg: &WatcherConfig,
    now_secs: i64,
    failure: Failure,
    credentials: &[(String, String)],
) {
    // Scrub before the cut so secrets never reach last_errors.
    let entry = crate::util::truncate(
        &diag::scrub_credentials_str(&failure.summary, credentials),
        STDERR_ENTRY_CAP,
    );
    let diag = db::WatcherPollDiag {
        outcome: failure.outcome,
        output: failure.output.as_deref(),
        duration_ms: failure.duration_ms,
    };
    let disabled = record_error(
        pool,
        integration_id,
        cfg,
        now_secs,
        entry.clone(),
        &diag,
        false,
    )
    .await;
    if disabled {
        notify_owner(pool, integration_id, |id, name| {
            format!(
                "[watcher-auto-disabled:{id}] Watcher '{name}' was auto-disabled after {n} \
                 consecutive failures. Last error: {err} \
                 \n\nDiagnose, fix the upstream issue, and call \
                 `update_watcher(integration_id=\"{id}\", enabled=true)` once ready. The next \
                 attempt will run on the dispatcher's next tick after re-enable.",
                n = AUTO_DISABLE_THRESHOLD,
                err = entry
            )
        })
        .await;
    }
}

/// Records one more consecutive error; returns whether it disabled the watcher.
async fn record_error(
    pool: &SqlitePool,
    integration_id: &str,
    cfg: &WatcherConfig,
    now_secs: i64,
    entry: String,
    diag: &db::WatcherPollDiag<'_>,
    force_disable: bool,
) -> bool {
    let errors = cfg.consecutive_errors.saturating_add(1);
    let disable = force_disable || (errors >= AUTO_DISABLE_THRESHOLD && cfg.enabled);
    let mut last_errors = preserved_last_errors(cfg);
    last_errors.push(entry);
    let excess = last_errors.len().saturating_sub(LAST_ERRORS_RING_CAP);
    last_errors.drain(..excess);
    let result = db::update_watcher_after_poll(
        pool,
        integration_id,
        compute_next_on_error(cfg, errors, now_secs),
        None,
        now_secs,
        errors,
        &json!(last_errors),
        disable.then_some(false),
        diag,
    )
    .await;
    if let Err(error) = result {
        warn!(%integration_id, %error, "watcher: failed to record error state");
    }
    disable
}

/// Disables a watcher whose launcher code changed since auto mode approved it
/// (`reason` says what) and tells the owner how to get it re-approved.
pub(super) async fn disable_for_script_drift(
    pool: &SqlitePool,
    cfg: &WatcherConfig,
    integration_id: &str,
    now_secs: i64,
    refusal: &crate::approval::LaunchRefusal,
) {
    let reason = &refusal.reason;
    let summary = format!("auto mode refused this poll: {reason}");
    let diag = db::WatcherPollDiag {
        outcome: "error",
        output: None,
        duration_ms: None,
    };
    let entry = crate::util::truncate(&summary, STDERR_ENTRY_CAP);
    record_error(pool, integration_id, cfg, now_secs, entry, &diag, true).await;
    let (review, which) = match refusal.change {
        Some(change) => (change.trim_end_matches('.'), "the changed"),
        None => ("Review the change", "the same"),
    };
    notify_owner(pool, integration_id, |id, name| {
        format!(
            "[watcher-auto-disabled:{id}] Watcher '{name}' was disabled because {reason}. \
             {review}, then call `update_watcher(integration_id=\"{id}\", \
             poll_command=<{which} command>, enabled=true)` to have it re-approved."
        )
    })
    .await;
}

/// Best-effort notice to the owning agent: the creator if an agent made it,
/// else the first live attachment.
async fn notify_owner(
    pool: &SqlitePool,
    integration_id: &str,
    payload: impl FnOnce(&str, &str) -> String,
) {
    let result = async {
        let Some(integration) = db::get_integration(pool, integration_id).await? else {
            return Ok(());
        };
        let target_id = if integration.created_by_kind == "agent" {
            Some(integration.created_by_id.clone())
        } else {
            db::get_agents_for_integration(pool, integration_id)
                .await?
                .into_iter()
                .find(|a| !matches!(a.status, db::AgentStatus::Terminated))
                .map(|a| a.id)
        };
        let Some(target_id) = target_id else {
            return Ok(());
        };
        let payload = payload(integration_id, &integration.title);
        db::create_message(
            pool,
            db::NewMessage {
                msg_type: MessageType::System,
                ..db::NewMessage::new(&MessageSender::System, &target_id, &payload)
            },
        )
        .await
        .map(drop)
    }
    .await;
    if let Err(error) = result {
        warn!(%integration_id, %error, "watcher: owner notice not posted");
    }
}

/// next_fire_at after a non-error poll: continuous mode reissues now,
/// interval mode adds interval_seconds.
fn compute_next_no_fire(cfg: &WatcherConfig, now_secs: i64) -> i64 {
    now_secs + i64::from(cfg.interval_seconds)
}

/// next_fire_at after an error: `max(interval_seconds,1) * 2^N` capped at
/// 300s, N = post-increment consecutive_errors.
fn compute_next_on_error(cfg: &WatcherConfig, new_err_count: u32, now_secs: i64) -> i64 {
    let base = cfg.interval_seconds.max(1);
    let n = new_err_count.min(BACKOFF_N_CAP);
    let factor = 1u32.checked_shl(n).unwrap_or(u32::MAX);
    let backoff = base.saturating_mul(factor).min(ERROR_BACKOFF_CAP_SECS);
    now_secs + backoff as i64
}

pub(super) async fn apply_tight_loop_floor(cfg: &WatcherConfig, elapsed: Duration) {
    if cfg.interval_seconds == 0 && elapsed < TIGHT_LOOP_FLOOR {
        tokio::time::sleep(TIGHT_LOOP_FLOOR).await;
    }
}

/// One-line `last_errors` entry: exit code plus the scrubbed stderr head.
pub(super) fn summarize_stderr(
    stderr: &[u8],
    exit_code: i32,
    credentials: &[(String, String)],
) -> String {
    let s = String::from_utf8_lossy(stderr);
    let scrubbed = diag::scrub_credentials_str(&s, credentials);
    let trimmed = scrubbed.trim();
    let head: String = trimmed.chars().take(200).collect();
    if trimmed.is_empty() {
        format!("exit {} (no stderr)", exit_code)
    } else {
        format!("exit {}: {}", exit_code, head)
    }
}

/// Defers the next check without polling when no live target or workspace
/// exists; the error counter is untouched.
pub(super) async fn advance_no_target(
    pool: &SqlitePool,
    watcher: &Integration,
    cfg: &WatcherConfig,
    outcome: &'static str,
) {
    let now_secs = chrono::Utc::now().timestamp();
    // A continuous watcher would otherwise redo this bookkeeping every tick.
    let retry_seconds = i64::from(cfg.interval_seconds).max(30);
    if let Err(error) =
        db::defer_watcher_without_poll(pool, &watcher.id, now_secs + retry_seconds, outcome).await
    {
        warn!(integration_id = %watcher.id, %error, "watcher: failed to defer readiness check");
    } else if cfg.last_poll_outcome.as_deref() != Some(outcome) {
        tracing::debug!(integration_id = %watcher.id, watcher_name = %watcher.title,
            reason = outcome, retry_seconds,
            "watcher: polling deferred; no poll executed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::fixtures;
    use std::time::Instant;

    fn cfg_with(interval_seconds: u32) -> WatcherConfig {
        serde_json::from_value(json!({
            "poll_command": "echo",
            "interval_seconds": interval_seconds,
            "on_fire_message": "fired",
            "last_errors_version": 1,
        }))
        .unwrap()
    }

    #[test]
    fn next_fire_and_error_backoff() {
        assert_eq!(compute_next_no_fire(&cfg_with(0), 1_000), 1_000);
        assert_eq!(compute_next_no_fire(&cfg_with(30), 1_000), 1_030);
        // `max(interval, 1) * 2^N` capped at 300s, without overflow at huge N.
        for (interval, n, expected) in [
            (0, 1, 1_002),
            (0, 4, 1_016),
            (0, 10, 1_300),
            (30, 1, 1_060),
            (30, 4, 1_300),
            (30, 20, 1_300),
            (60, 100, 1_300),
            (60, u32::MAX, 1_300),
            (300, 1, 1_300),
            (300, 5, 1_300),
        ] {
            assert_eq!(
                compute_next_on_error(&cfg_with(interval), n, 1_000),
                expected,
                "interval={interval} n={n}"
            );
        }
    }

    #[test]
    fn summarize_stderr_scrubs_and_caps() {
        assert_eq!(summarize_stderr(b"", 1, &[]), "exit 1 (no stderr)");
        assert_eq!(
            summarize_stderr(b"connection refused\n", 7, &[]),
            "exit 7: connection refused"
        );
        let long = summarize_stderr("x".repeat(1_000).as_bytes(), 2, &[]);
        assert_eq!(long, format!("exit 2: {}", "x".repeat(200)));

        let creds = [("BOT_TOKEN".to_string(), "12345:secret-token".to_string())];
        let leaked = b"curl failed: Bearer 12345:secret-token rejected by upstream";
        let summary = summarize_stderr(leaked, 22, &creds);
        assert!(summary.contains("[REDACTED:BOT_TOKEN]"));
        assert!(!summary.contains("12345:secret-token"));

        // Scrubbing precedes the 200-char cut, so a straddling secret leaves no part.
        let (prefix, suffix) = ("distinct-prefix", "distinct-suffix");
        let secret = format!("{prefix}{}{suffix}", "s".repeat(80));
        let raw = format!("{}{}tail", "x".repeat(190), secret);
        let summary = summarize_stderr(raw.as_bytes(), 7, &[("GH_TOKEN".to_string(), secret)]);
        assert!(summary.contains("[REDAC"));
        assert!(!summary.contains(prefix));
        assert!(!summary.contains(suffix));
    }

    #[tokio::test]
    async fn tight_loop_floor_sleeps_only_after_fast_continuous_runs() {
        for (interval, run_ms, sleeps) in [(0, 5, true), (30, 5, false), (0, 150, false)] {
            let start = Instant::now();
            apply_tight_loop_floor(&cfg_with(interval), Duration::from_millis(run_ms)).await;
            let waited = start.elapsed();
            if sleeps {
                assert!(waited >= Duration::from_millis(95), "interval={interval}");
            } else {
                assert!(
                    waited < Duration::from_millis(50),
                    "interval={interval} run={run_ms}"
                );
            }
        }
    }

    #[test]
    fn render_on_fire_template_cases() {
        let file = "/workspace/agents/a1/.watcher/abc-123.last_output";
        for (template, stdout, overflow, expected) in [
            (
                "[{watcher_name}@{timestamp}] id={watcher_id} stdout={stdout} file={overflow_path}",
                "raw-stdout-here",
                Some(file),
                format!(
                    "[telegram-watcher@2026-05-03T12:00:00Z] id=abc-123 \
                     stdout=raw-stdout-here file={file}"
                ),
            ),
            (
                "Full at: {overflow_path}",
                "x",
                None,
                "Full at: <no overflow file>".to_string(),
            ),
            // Substituted stdout is never re-interpreted as a template.
            (
                "time={timestamp} {stdout}",
                "incoming {timestamp} {overflow_path}",
                Some(file),
                "time=2026-05-03T12:00:00Z incoming {timestamp} {overflow_path}".to_string(),
            ),
            (
                "watcher={watcher_id} unknown={foo}",
                "_",
                None,
                "watcher=abc-123 unknown={foo}".to_string(),
            ),
        ] {
            let out = render_on_fire_template(
                template,
                stdout,
                "2026-05-03T12:00:00Z",
                "telegram-watcher",
                "abc-123",
                overflow,
            );
            assert_eq!(out, expected, "{template}");
        }
    }

    #[test]
    fn oversized_stdout_is_cut_by_chars_with_a_pointer_to_the_rest() {
        let with_file = "\n[stdout truncated to 4096B inline. Full payload at /ws/out — call \
                         `read_file` if you need the rest.]";
        let without_file = "\n[stdout truncated to 4096B inline; overflow file unavailable \
                            (no per-agent workspace).]";
        let at_cap = "x".repeat(4096);
        let over = "x".repeat(5000);
        let multibyte = "é".repeat(2049);
        for (stdout, path, expected) in [
            (&at_cap, None, at_cap.clone()),
            (&over, Some("/ws/out"), format!("{at_cap}…{with_file}")),
            (&over, None, format!("{at_cap}…{without_file}")),
            (&multibyte, None, format!("{multibyte}…{without_file}")),
        ] {
            assert_eq!(truncate_fire_inline(stdout.clone(), path), expected);
        }
    }

    async fn notices(pool: &SqlitePool, owner: &db::Agent, watcher: &Integration) -> Vec<String> {
        let prefix = format!("[watcher-auto-disabled:{}]", watcher.id);
        let inbox = db::get_agent_inbox(pool, &owner.id, true).await.unwrap();
        let payloads = inbox.into_iter().map(|message| message.payload);
        payloads.filter(|text| text.starts_with(&prefix)).collect()
    }

    #[tokio::test]
    async fn error_accounting_scrubs_saturates_and_auto_disables() {
        let pool = crate::test_support::pool().await;
        let owner = crate::test_support::agent(&pool, "owner").await;
        let creds = [("BOT_TOKEN".to_string(), "12345:secret-token".to_string())];
        for (before, after, disabled) in [
            (0, 1, false),
            (18, 19, false),
            (19, 20, true),
            (u32::MAX, u32::MAX, true),
        ] {
            let mut cfg = cfg_with(30);
            cfg.consecutive_errors = before;
            let row = fixtures::watcher(&pool, &owner.id, &json!(cfg)).await;
            let failure = Failure::new("Bearer 12345:secret-token rejected", "error", None);
            handle_error(&pool, &row.id, &cfg, 1_000, failure, &creds).await;
            let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
            let stored: WatcherConfig = serde_json::from_value(stored.config).unwrap();
            assert_eq!(stored.consecutive_errors, after, "before={before}");
            assert_eq!(stored.enabled, !disabled, "before={before}");
            assert_eq!(
                stored.last_errors,
                vec!["Bearer [REDACTED:BOT_TOKEN] rejected".to_string()]
            );
            let expected = disabled.then(|| {
                format!(
                    "[watcher-auto-disabled:{id}] Watcher 'test-watcher' was auto-disabled after \
                     20 consecutive failures. Last error: Bearer [REDACTED:BOT_TOKEN] rejected \
                     \n\nDiagnose, fix the upstream issue, and call \
                     `update_watcher(integration_id=\"{id}\", enabled=true)` once ready. The next \
                     attempt will run on the dispatcher's next tick after re-enable.",
                    id = row.id
                )
            });
            assert_eq!(notices(&pool, &owner, &row).await, Vec::from_iter(expected));
        }
    }

    #[tokio::test]
    async fn script_drift_disables_and_tells_the_owner_how_to_reapprove() {
        let pool = crate::test_support::pool().await;
        let owner = crate::test_support::agent(&pool, "owner").await;
        let cfg = cfg_with(30);
        let row = fixtures::watcher(&pool, &owner.id, &json!(cfg)).await;
        let drift = "poll.sh changed".into();
        disable_for_script_drift(&pool, &cfg, &row.id, 1_000, &drift).await;
        let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
        let stored: WatcherConfig = serde_json::from_value(stored.config).unwrap();
        assert!(!stored.enabled);
        assert_eq!(
            stored.last_errors,
            ["auto mode refused this poll: poll.sh changed"]
        );
        let expected = format!(
            "[watcher-auto-disabled:{id}] Watcher 'test-watcher' was disabled because poll.sh \
             changed. Review the change, then call `update_watcher(integration_id=\"{id}\", \
             poll_command=<the same command>, enabled=true)` to have it re-approved.",
            id = row.id
        );
        assert_eq!(
            notices(&pool, &owner, &row).await,
            std::slice::from_ref(&expected)
        );
        let denied = crate::approval::LaunchRefusal {
            reason: "a rule blocks it".into(),
            change: Some("Mount less."),
        };
        disable_for_script_drift(&pool, &cfg, &row.id, 2_000, &denied).await;
        let expected = expected
            .replace("poll.sh changed", "a rule blocks it")
            .replace("Review the change", "Mount less")
            .replace("the same", "the changed");
        assert!(notices(&pool, &owner, &row).await.contains(&expected));
    }
}
