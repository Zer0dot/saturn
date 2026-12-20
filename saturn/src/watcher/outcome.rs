//! Poll-outcome handling: fire side effects, error accounting (backoff +
//! auto-disable), and the next-fire-at policy helpers.

use super::diag;
use super::state_write::{apply_poll_outcome, vec_to_json_array};
use crate::api::integrations::WatcherConfig;
use crate::config::Config;
use crate::db::{self, Integration, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use chrono::TimeZone;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tracing::{info, warn};

/// 4KB head taken from stdout on fire; full payload also written to
/// `/workspace/agents/<agent>/.watcher/<id>.last_output` for `read_file`.
/// Stays well under the executor's 30K tool-response cap.
pub(super) const STDOUT_INLINE_CAP: usize = 4096;

/// Per-stderr-entry cap (4KB).
const STDERR_ENTRY_CAP: usize = 4096;

/// Ring-buffer cap on `last_errors` (FIFO, oldest dropped). Survives
/// success resets — unlike `consecutive_errors`, `last_errors` persists
/// across streaks for post-recovery diagnostics.
const LAST_ERRORS_RING_CAP: usize = 5;

/// `last_errors` entries written before this boundary were raw and may contain
/// arbitrary historic secrets. They cannot be safely redacted after the fact,
/// so ordinary rewrites purge them instead of carrying them forward.
pub(super) const SCRUBBED_LAST_ERRORS_VERSION: u8 = 1;

pub(super) fn preserved_last_errors(cfg: &WatcherConfig) -> Vec<String> {
    if cfg.last_errors_version >= SCRUBBED_LAST_ERRORS_VERSION {
        cfg.last_errors.clone()
    } else {
        Vec::new()
    }
}

/// After this many consecutive errors, the watcher is disabled
/// (`enabled=false`) and a `[watcher-auto-disabled:...]` message lands
/// in the owner's inbox — distinct prefix so the prompt's trigger rule skips it.
const AUTO_DISABLE_THRESHOLD: u32 = 20;

/// If continuous mode (`interval_seconds=0`) and the run finished under
/// this floor, sleep before reissuing — stops a misconfigured poll_command
/// (fails fast without reaching the network) from hammering at 100s of Hz.
const TIGHT_LOOP_FLOOR: Duration = Duration::from_millis(100);

/// Max backoff on consecutive errors (`base * 2^N` climbs fast — N=10,
/// base=1 already wants 1024s). Agents shouldn't be locked out longer.
const ERROR_BACKOFF_CAP_SECS: u32 = 300;

/// Caps N before `2^N`; `2^16=65536` already saturates past the backoff
/// cap, and bounding N keeps `2^N` itself from overflowing u32.
const BACKOFF_N_CAP: u32 = 16;

pub(super) enum Delivery<'a> {
    Reply(&'a db::CommunicationReplyDelivery),
    Chat { previous: &'a str, next: &'a str },
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_fire(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    config: &Arc<Config>,
    interrupt_map: &crate::InterruptMap,
    watcher: &Integration,
    target: &db::Agent,
    cfg: &WatcherConfig,
    workspace_dir: Option<&std::path::Path>,
    stdout: Vec<u8>,
    now_secs: i64,
    duration_ms: i64,
    credentials: &[(String, String)],
    delivery: Option<Delivery<'_>>,
) -> bool {
    let stdout_str = String::from_utf8_lossy(&stdout).to_string();
    // Scrub applies only to the diag-only path; the agent-facing trigger
    // prompt and overflow file stay unscrubbed (agent's own data, unlike
    // the canvas-wide `list_watchers` surface exposing `last_poll_output`).
    let truncated_for_diag = diag::truncate_for_diag(&stdout, credentials);

    // Writes full stdout to the overflow file for read_file. Best-effort:
    // write failure logs but doesn't suppress the fire (fire-and-warn beats
    // losing the message entirely).
    let overflow_path: Option<String> = match workspace_dir {
        Some(ws) => {
            let _guard = crate::workspace::lock_agent_workspace(&target.id).await;
            let live = matches!(db::get_agent(pool, &target.id).await,
                Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated);
            if !live {
                None
            } else {
                let watcher_dir = ws.join(".watcher");
                let path = watcher_dir.join(format!("{}.last_output", watcher.id));
                let write_path = path.clone();
                let full_stdout = stdout.clone();
                match crate::tools::agent_fs::with_agent_fs_config(&config.tools.bash, move || {
                    std::fs::create_dir_all(&watcher_dir)?;
                    std::fs::write(write_path, full_stdout)
                })
                .await
                {
                    Ok(Ok(())) => {
                        let (owner, key) = (&watcher.created_by_id, &cfg.poll_command);
                        crate::approval::note_watcher_output(pool, owner, key, &path, &stdout)
                            .await;
                        Some(path.to_string_lossy().to_string())
                    }
                    Ok(Err(error)) => {
                        warn!(integration_id = %watcher.id, %error, "watcher overflow file write failed");
                        None
                    }
                    Err(error) => {
                        warn!(integration_id = %watcher.id, %error, "watcher overflow isolation failed");
                        None
                    }
                }
            }
        }
        None => None, // legacy non-isolated workspace — no overflow file
    };

    let inline = truncate_fire_inline(stdout_str, overflow_path.as_deref());
    let public_stdout = diag::scrub_credentials_str(&String::from_utf8_lossy(&stdout), credentials);
    let public_inline = truncate_fire_inline(public_stdout, overflow_path.as_deref());

    // Substitute the on_fire_message placeholders, then prepend
    // `[trigger:watcher:<id>]` so the trigger rule sees it even if the template omits it.
    let timestamp = chrono::Utc
        .timestamp_opt(now_secs, 0)
        .single()
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| now_secs.to_string());
    let body = render_on_fire_template(
        &cfg.on_fire_message,
        &inline,
        &timestamp,
        &watcher.title,
        &watcher.id,
        overflow_path.as_deref(),
    );
    // Prefix built via events::build_trigger_prefix, shared with scheduler
    // and webhook paths for one trigger-rule detection surface.
    let payload = {
        let mut p = events::build_trigger_prefix(&watcher.kind, &watcher.id);
        p.push_str(&body);
        p
    };
    let public_body = diag::scrub_credentials_str(
        &render_on_fire_template(
            &cfg.on_fire_message,
            &public_inline,
            &timestamp,
            &watcher.title,
            &watcher.id,
            overflow_path.as_deref(),
        ),
        credentials,
    );
    let public_payload = {
        let mut payload = events::build_trigger_prefix(&watcher.kind, &watcher.id);
        payload.push_str(&public_body);
        payload
    };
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
        Ok(None) => return false, // deleted while the poll was running
        Ok(Some(_)) => return false,
        Err(error) => {
            warn!(integration_id = %watcher.id, %error, "watcher: delivery configuration unavailable");
            return false;
        }
    };
    if matches!(delivery, Some(Delivery::Chat { .. })) && persistent != cfg.persistent {
        return false; // reconnect with a consistent cursor commit policy
    }
    // Persistent: System message into the target's inbox (permanent history).
    // Default: ephemeral fork, same spawn-callback ask shape as schedule fires.
    let mut delivered = false;
    if persistent {
        let sender = MessageSender::System;
        let urgency = if priority {
            db::Urgency::Priority
        } else {
            db::Urgency::Normal
        };
        // Match priority send_message: signal BEFORE enqueue, so the dispatcher
        // cannot install a fresh turn channel and then accidentally interrupt it.
        if priority {
            crate::interrupt::signal(
                interrupt_map,
                &target.id,
                crate::interrupt::InterruptCause::PriorityMessage,
            );
        }
        let enqueued = if let Some(Delivery::Reply(delivery)) = delivery {
            db::enqueue_communication_reply_message(
                pool,
                &watcher.id,
                &target.id,
                urgency,
                &payload,
                delivery,
            )
            .await
        } else if let Some(Delivery::Chat { previous, next }) = delivery {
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
        } else {
            db::create_message(
                pool,
                &sender,
                &target.id,
                MessageType::System,
                urgency,
                None,
                &payload,
                None,
                None,
            )
            .await
            .map(Some)
        };
        match enqueued {
            Ok(Some(msg)) => {
                delivered = true;
                events::emit_message_sent_with_payload(events, &msg, public_payload.clone());
                events::emit(
                    events,
                    SystemEvent::TriggerFired {
                        integration_id: watcher.id.clone(),
                        agent_id: target.id.clone(),
                        kind: watcher.kind.clone(),
                        at: now_secs,
                        message_preview: preview,
                    },
                );
                info!(
                    integration_id = %watcher.id,
                    agent_id = %target.id,
                    "watcher: fired"
                );
            }
            Ok(None) => {}
            Err(e) => warn!(
                integration_id = %watcher.id,
                target_id = %target.id,
                error = %e,
                "watcher: failed to enqueue trigger message"
            ),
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
        // Long polls widen the fire window: recheck so a target terminated
        // mid-poll doesn't get a live fork turn. State still advances below.
        match db::get_agent(pool, &target.id).await {
            Ok(Some(a)) if !matches!(a.status, db::AgentStatus::Terminated) => {}
            Ok(_) => {
                info!(
                    integration_id = %watcher.id,
                    target_id = %target.id,
                    "watcher: target terminated or deleted mid-poll; skipping ephemeral fire"
                );
                advance_after_fire(
                    pool,
                    watcher,
                    cfg,
                    now_secs,
                    duration_ms,
                    &truncated_for_diag,
                )
                .await;
                return false;
            }
            Err(e) => {
                warn!(
                    integration_id = %watcher.id,
                    target_id = %target.id,
                    error = %e,
                    "watcher: target recheck failed; skipping ephemeral fire"
                );
                advance_after_fire(
                    pool,
                    watcher,
                    cfg,
                    now_secs,
                    duration_ms,
                    &truncated_for_diag,
                )
                .await;
                return false;
            }
        }
        match crate::trigger_fork::spawn_trigger_fork(
            crate::trigger_fork::TriggerForkContext {
                pool,
                events,
                interrupt_map,
                workspace: &config.workspace,
            },
            watcher,
            &body,
            &public_body,
            target,
        )
        .await
        {
            Ok(fork_id) => {
                delivered = true;
                // Mirrors the scheduler's ephemeral path: agent_id names the fork.
                events::emit(
                    events,
                    SystemEvent::TriggerFired {
                        integration_id: watcher.id.clone(),
                        agent_id: fork_id.clone(),
                        kind: watcher.kind.clone(),
                        at: now_secs,
                        message_preview: preview,
                    },
                );
                info!(
                    integration_id = %watcher.id,
                    agent_id = %target.id,
                    fork_id = %fork_id,
                    "watcher: fired (ephemeral fork)"
                );
            }
            Err(e) => warn!(
                integration_id = %watcher.id,
                target_id = %target.id,
                error = %e,
                "watcher: failed to spawn ephemeral fork for fire"
            ),
        }
    }

    advance_after_fire(
        pool,
        watcher,
        cfg,
        now_secs,
        duration_ms,
        &truncated_for_diag,
    )
    .await;
    delivered
}

/// Post-fire state write shared by every fire exit (delivered or skipped):
/// advances next_fire_at + last_fire_at, resets consecutive_errors (last_errors
/// persists across streaks). If this DB write fails, next_fire_at won't advance
/// and the tick re-fires (duplicate alert) — logged loudly, not retried
/// (duplicate fire is the cheaper failure mode vs a retry-cascade).
async fn advance_after_fire(
    pool: &SqlitePool,
    watcher: &Integration,
    cfg: &WatcherConfig,
    now_secs: i64,
    duration_ms: i64,
    truncated_for_diag: &str,
) {
    let next_fire_at = compute_next_no_fire(cfg, now_secs);
    let preserved_last_errors = vec_to_json_array(&preserved_last_errors(cfg));
    apply_poll_outcome(
        pool,
        &watcher.id,
        next_fire_at,
        Some(now_secs),
        now_secs,
        0,
        &preserved_last_errors,
        None,
        &db::WatcherPollDiag {
            outcome: "fired",
            output: Some(truncated_for_diag),
            duration_ms: Some(duration_ms),
        },
        "watcher: post-fire DB UPDATE failed; next tick may re-fire (duplicate alert)",
    )
    .await;
}

fn truncate_fire_inline(stdout: String, overflow_path: Option<&str>) -> String {
    if stdout.len() <= STDOUT_INLINE_CAP {
        return stdout;
    }
    let boundary = stdout
        .char_indices()
        .nth(STDOUT_INLINE_CAP)
        .map(|(index, _)| index)
        .unwrap_or(stdout.len());
    let head = &stdout[..boundary];
    match overflow_path {
        Some(path) => format!(
            "{}…\n[stdout truncated to {}B inline. Full payload at {} — call \
             `read_file` if you need the rest.]",
            head, STDOUT_INLINE_CAP, path
        ),
        None => format!(
            "{}…\n[stdout truncated to {}B inline; overflow file unavailable \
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_error(
    pool: &SqlitePool,
    integration_id: &str,
    cfg: &WatcherConfig,
    now_secs: i64,
    stderr_summary: String,
    diag_outcome: &str,
    diag_output: Option<&str>,
    diag_duration_ms: Option<i64>,
    credentials: &[(String, String)],
) {
    let new_err_count = cfg_consecutive_after_error(cfg.consecutive_errors);
    // Scrub BEFORE truncation+ring-push so secrets never reach last_errors.
    // diag_output is already scrubbed via combine_stdio_for_diag; this covers
    // the stderr_summary path that bypassed truncate_for_diag.
    let scrubbed_summary = diag::scrub_credentials_str(&stderr_summary, credentials);
    let truncated = truncate_stderr_entry(&scrubbed_summary);

    // FIFO ring, oldest dropped when over cap. Not reset on success elsewhere —
    // last_errors is a sliding window across streaks, unlike consecutive_errors.
    let mut new_last_errors = preserved_last_errors(cfg);
    new_last_errors.push(truncated.clone());
    while new_last_errors.len() > LAST_ERRORS_RING_CAP {
        new_last_errors.remove(0);
    }
    let last_errors_json = vec_to_json_array(&new_last_errors);

    let next_fire_at = compute_next_on_error(cfg, new_err_count, now_secs);
    let should_auto_disable = new_err_count >= AUTO_DISABLE_THRESHOLD && cfg.enabled;

    apply_poll_outcome(
        pool,
        integration_id,
        next_fire_at,
        None,
        now_secs,
        new_err_count,
        &last_errors_json,
        if should_auto_disable {
            Some(false)
        } else {
            None
        },
        &db::WatcherPollDiag {
            outcome: diag_outcome,
            output: diag_output,
            duration_ms: diag_duration_ms,
        },
        "watcher: failed to record error state",
    )
    .await;

    // Notify the owning agent so they can debug + re-enable; distinct
    // prefix from [trigger:watcher:...] so the prompt's trigger rule skips it.
    if should_auto_disable {
        if let Err(e) = post_auto_disable_notification(pool, integration_id, &truncated).await {
            warn!(
                integration_id = %integration_id,
                error = %e,
                "watcher: failed to post auto-disable notification"
            );
        }
    }
}

/// Truncates a stderr summary to `STDERR_ENTRY_CAP` chars at a UTF-8 boundary.
fn truncate_stderr_entry(s: &str) -> String {
    crate::util::truncate(s, STDERR_ENTRY_CAP)
}

/// Disables a watcher whose launcher code changed since auto mode approved it
/// (`reason` says what) and tells the owner how to get it re-approved.
pub(super) async fn disable_for_script_drift(
    pool: &SqlitePool,
    cfg: &WatcherConfig,
    integration_id: &str,
    now_secs: i64,
    reason: &str,
) {
    let summary = format!("auto mode refused this poll: {reason}");
    let mut last_errors = preserved_last_errors(cfg);
    last_errors.push(truncate_stderr_entry(&summary));
    while last_errors.len() > LAST_ERRORS_RING_CAP {
        last_errors.remove(0);
    }
    let errors = cfg_consecutive_after_error(cfg.consecutive_errors);
    apply_poll_outcome(
        pool,
        integration_id,
        compute_next_on_error(cfg, errors, now_secs),
        None,
        now_secs,
        errors,
        &vec_to_json_array(&last_errors),
        Some(false),
        &db::WatcherPollDiag {
            outcome: "error",
            output: None,
            duration_ms: None,
        },
        "watcher: failed to record script drift",
    )
    .await;
    let notice = |id: &str, name: &str| {
        format!(
            "[watcher-auto-disabled:{id}] Watcher '{name}' was disabled because {reason}. \
             Review the change, then call `update_watcher(integration_id=\"{id}\", \
             poll_command=<the same command>, enabled=true)` to have it re-approved."
        )
    };
    if let Err(e) = notify_owner(pool, integration_id, notice).await {
        warn!(integration_id = %integration_id, error = %e, "watcher: drift notice not posted");
    }
}

/// Posts a `[watcher-auto-disabled:<id>]` message to the owner; best-effort, no retry.
async fn post_auto_disable_notification(
    pool: &SqlitePool,
    integration_id: &str,
    last_error: &str,
) -> Result<(), sqlx::Error> {
    notify_owner(pool, integration_id, |id, name| {
        format!(
            "[watcher-auto-disabled:{id}] Watcher '{name}' was auto-disabled after {n} \
             consecutive failures. Last error: {err} \
             \n\nDiagnose, fix the upstream issue, and call \
             `update_watcher(integration_id=\"{id}\", enabled=true)` once ready. The next \
             attempt will run on the dispatcher's next tick after re-enable.",
            n = AUTO_DISABLE_THRESHOLD,
            err = last_error
        )
    })
    .await
}

async fn notify_owner(
    pool: &SqlitePool,
    integration_id: &str,
    payload: impl FnOnce(&str, &str) -> String,
) -> Result<(), sqlx::Error> {
    let Some(integration) = db::get_integration(pool, integration_id).await? else {
        return Ok(()); // already deleted between the UPDATE and now; nothing to notify
    };
    // Owning agent: creator if kind=agent, else fall back to first attached.
    let target_id: Option<String> = if integration.created_by_kind == "agent" {
        Some(integration.created_by_id.clone())
    } else {
        db::get_agents_for_integration(pool, integration_id)
            .await?
            .into_iter()
            .find(|a| !matches!(a.status, db::AgentStatus::Terminated))
            .map(|a| a.id)
    };
    let Some(target_id) = target_id else {
        return Ok(()); // orphan; nothing to notify
    };

    let payload = payload(integration_id, &integration.title);

    db::create_message(
        pool,
        &MessageSender::System,
        &target_id,
        MessageType::System,
        db::Urgency::Normal,
        None,
        &payload,
        None,
        None,
    )
    .await?;
    Ok(())
}

/// Saturating-adds the error counter (feeds backoff + auto-disable) without wrapping.
pub(super) fn cfg_consecutive_after_error(prev: u32) -> u32 {
    prev.saturating_add(1)
}

/// next_fire_at after a non-error poll: continuous mode reissues now,
/// interval mode adds interval_seconds. Tight-loop wait happens elsewhere.
pub(super) fn compute_next_no_fire(cfg: &WatcherConfig, now_secs: i64) -> i64 {
    if cfg.interval_seconds == 0 {
        now_secs
    } else {
        now_secs + cfg.interval_seconds as i64
    }
}

/// next_fire_at after an error: `max(interval_seconds,1) * 2^N` capped at
/// 300s, N = post-increment consecutive_errors. saturating_mul + N-cap
/// prevent overflow on long failure streaks.
fn compute_next_on_error(cfg: &WatcherConfig, new_err_count: u32, now_secs: i64) -> i64 {
    let base = cfg.interval_seconds.max(1);
    let n = new_err_count.min(BACKOFF_N_CAP);
    let factor = 1u32.checked_shl(n).unwrap_or(u32::MAX);
    let backoff = base.saturating_mul(factor).min(ERROR_BACKOFF_CAP_SECS);
    now_secs + backoff as i64
}

/// Sleeps TIGHT_LOOP_FLOOR if continuous-mode and the run finished
/// suspiciously fast, capping a misconfigured poll_command's rate.
pub(super) async fn apply_tight_loop_floor(cfg: &WatcherConfig, elapsed: Duration) {
    if cfg.interval_seconds == 0 && elapsed < TIGHT_LOOP_FLOOR {
        tokio::time::sleep(TIGHT_LOOP_FLOOR).await;
    }
}

/// Truncates stderr to a single-line summary with exit code, for
/// meaningful `last_errors` entries without a full dump.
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

/// Advances next_fire_at without polling when no live target exists (no
/// attached/live agent, or workspace unprovisioned). Error counter untouched.
pub(super) async fn advance_no_target(
    pool: &SqlitePool,
    watcher: &db::Integration,
    cfg: &WatcherConfig,
    outcome: &'static str,
) {
    let now_secs = chrono::Utc::now().timestamp();
    // Continuous watchers normally reissue immediately. Without a ready target
    // that would repeat only DB bookkeeping on every dispatcher tick.
    let retry_seconds = i64::from(cfg.interval_seconds).max(30);
    if let Err(error) =
        db::defer_watcher_without_poll(pool, &watcher.id, now_secs + retry_seconds, outcome).await
    {
        tracing::warn!(integration_id = %watcher.id, error = %error,
            "watcher: failed to defer readiness check");
    } else if cfg.last_poll_outcome.as_deref() != Some(outcome) {
        tracing::debug!(integration_id = %watcher.id, watcher_name = %watcher.title,
            reason = outcome, retry_seconds,
            "watcher: polling deferred; no poll executed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn cfg_with(interval_seconds: u32) -> WatcherConfig {
        WatcherConfig {
            poll_command: "echo".into(),
            interval_seconds,
            on_fire_message: "fired".into(),
            timeout_seconds: 5,
            description: None,
            persistent: false,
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

    #[test]
    fn next_fire_continuous_is_now() {
        let cfg = cfg_with(0);
        assert_eq!(compute_next_no_fire(&cfg, 1_000), 1_000);
    }

    #[test]
    fn next_fire_interval_advances_by_seconds() {
        let cfg = cfg_with(30);
        assert_eq!(compute_next_no_fire(&cfg, 1_000), 1_030);
    }

    #[test]
    fn error_backoff_continuous_mode_grows_exponentially_from_1s_base() {
        // interval=0 → base=1. N=1 → 2s; N=4 → 16s; N=10 → cap at 300.
        let cfg = cfg_with(0);
        assert_eq!(compute_next_on_error(&cfg, 1, 1_000), 1_002);
        assert_eq!(compute_next_on_error(&cfg, 4, 1_000), 1_016);
        assert_eq!(compute_next_on_error(&cfg, 10, 1_000), 1_300);
    }

    #[test]
    fn error_backoff_interval_mode_caps_at_300s() {
        // base=30. N=1 → 60; N=4 → 480 capped to 300; N=20 → still 300.
        let cfg = cfg_with(30);
        assert_eq!(compute_next_on_error(&cfg, 1, 1_000), 1_060);
        assert_eq!(compute_next_on_error(&cfg, 4, 1_000), 1_300);
        assert_eq!(compute_next_on_error(&cfg, 20, 1_000), 1_300);
    }

    #[test]
    fn error_backoff_overflows_safely_at_huge_n() {
        // Defensive: N > BACKOFF_N_CAP (16) doesn't overflow; cap holds.
        let cfg = cfg_with(60);
        assert_eq!(compute_next_on_error(&cfg, 100, 1_000), 1_300);
        assert_eq!(compute_next_on_error(&cfg, u32::MAX, 1_000), 1_300);
    }

    #[test]
    fn error_backoff_starts_at_base_when_interval_already_at_cap() {
        // base=300 (already at the cap). N=any → 300 (cap holds).
        let cfg = cfg_with(300);
        assert_eq!(compute_next_on_error(&cfg, 1, 1_000), 1_300);
        assert_eq!(compute_next_on_error(&cfg, 5, 1_000), 1_300);
    }

    #[test]
    fn consecutive_errors_saturate_not_wrap() {
        assert_eq!(cfg_consecutive_after_error(u32::MAX), u32::MAX);
        assert_eq!(cfg_consecutive_after_error(0), 1);
        assert_eq!(cfg_consecutive_after_error(19), 20);
    }

    #[test]
    fn summarize_stderr_includes_exit_code() {
        let s = summarize_stderr(b"connection refused\n", 7, &[]);
        assert!(s.contains("exit 7"));
        assert!(s.contains("connection refused"));
    }

    #[test]
    fn summarize_stderr_handles_empty_output() {
        let s = summarize_stderr(b"", 1, &[]);
        assert_eq!(s, "exit 1 (no stderr)");
    }

    #[test]
    fn summarize_stderr_scrubs_secret_straddling_200_char_boundary() {
        let prefix = "distinct-prefix";
        let suffix = "distinct-suffix";
        let secret = format!("{prefix}{}{suffix}", "s".repeat(80));
        let raw = format!("{}{}tail", "x".repeat(190), secret);
        let summary = summarize_stderr(raw.as_bytes(), 7, &[("GH_TOKEN".to_string(), secret)]);
        assert!(summary.contains("[REDAC"));
        assert!(!summary.contains(prefix));
        assert!(!summary.contains(suffix));
    }

    #[test]
    fn summarize_stderr_truncates_long_output() {
        let big = "x".repeat(1_000);
        let s = summarize_stderr(big.as_bytes(), 2, &[]);
        // Truncated to 200 chars + the "exit 2: " prefix.
        assert!(s.starts_with("exit 2:"));
        assert!(
            s.len() < 250,
            "long stderr should be truncated: len={}",
            s.len()
        );
    }

    #[tokio::test]
    async fn tight_loop_floor_sleeps_for_fast_continuous_runs() {
        let cfg = cfg_with(0);
        let start = Instant::now();
        apply_tight_loop_floor(&cfg, Duration::from_millis(5)).await;
        assert!(start.elapsed() >= Duration::from_millis(95));
    }

    #[tokio::test]
    async fn tight_loop_floor_skipped_for_interval_mode() {
        let cfg = cfg_with(30);
        let start = Instant::now();
        apply_tight_loop_floor(&cfg, Duration::from_millis(5)).await;
        // No sleep — should return immediately.
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn tight_loop_floor_skipped_when_run_was_slow_enough() {
        let cfg = cfg_with(0);
        let start = Instant::now();
        apply_tight_loop_floor(&cfg, Duration::from_millis(150)).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn render_on_fire_template_substitutes_all_five_placeholders() {
        let out = render_on_fire_template(
            "[{watcher_name}@{timestamp}] id={watcher_id} stdout={stdout} file={overflow_path}",
            "raw-stdout-here",
            "2026-05-03T12:00:00Z",
            "telegram-watcher",
            "abc-123",
            Some("/workspace/agents/a1/.watcher/abc-123.last_output"),
        );
        assert_eq!(
            out,
            "[telegram-watcher@2026-05-03T12:00:00Z] id=abc-123 stdout=raw-stdout-here \
             file=/workspace/agents/a1/.watcher/abc-123.last_output"
        );
    }

    #[test]
    fn render_on_fire_template_handles_no_overflow_path() {
        let out = render_on_fire_template(
            "Full at: {overflow_path}",
            "x",
            "t",
            "n",
            "i",
            None, // legacy non-isolated mode
        );
        assert!(out.contains("<no overflow file>"));
    }

    #[test]
    fn render_on_fire_template_does_not_reinterpret_trigger_payload() {
        let out = render_on_fire_template(
            "time={timestamp} {stdout}",
            "incoming {timestamp} {overflow_path}",
            "now",
            "watcher",
            "id",
            Some("file"),
        );
        assert_eq!(out, "time=now incoming {timestamp} {overflow_path}");
    }

    #[test]
    fn render_on_fire_template_passes_unknown_placeholders_through() {
        // Unrecognized placeholders (e.g. {foo}) must pass through literally,
        // not get emptied.
        let out = render_on_fire_template(
            "watcher={watcher_id} unknown={foo}",
            "_",
            "_",
            "_",
            "id-here",
            None,
        );
        assert_eq!(out, "watcher=id-here unknown={foo}");
    }

    /// Regression: credentials leaked to stderr (e.g. `curl -v` echoing
    /// Authorization) must be scrubbed before `truncate_stderr_entry` persists
    /// the entry into `last_errors`.
    #[test]
    fn stderr_summary_to_last_errors_ring_is_scrubbed() {
        let creds = vec![("BOT_TOKEN".to_string(), "12345:secret-token".to_string())];
        let raw_stderr = b"curl failed: Bearer 12345:secret-token rejected by upstream";
        let summary = summarize_stderr(raw_stderr, 22, &creds);
        let ring_entry = truncate_stderr_entry(&summary);

        assert!(ring_entry.contains("[REDACTED:BOT_TOKEN]"));
        assert!(!ring_entry.contains("12345:secret-token"));
    }
}
