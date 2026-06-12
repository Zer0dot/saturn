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

/// 4KB head taken from stdout on fire. The full payload is also written to
/// an overflow file at `/workspace/agents/<agent>/.watcher/<integration_id>.last_output`
/// so the agent can `read_file` the rest if needed. Stays well under the
/// executor's 30K tool-response cap so fired messages never get truncated
/// downstream.
const STDOUT_INLINE_CAP: usize = 4096;

/// Per-stderr-entry cap (4KB).
const STDERR_ENTRY_CAP: usize = 4096;

/// Sliding window cap on the `last_errors` ring buffer. New errors push
/// to the back; oldest get dropped from the front when length exceeds
/// this. The window survives streak resets — `consecutive_errors`
/// resets on success, but `last_errors` persists for diagnostic
/// continuity (an agent debugging "why did this watcher flake earlier"
/// needs the prior errors even after a recovery).
const LAST_ERRORS_RING_CAP: usize = 5;

/// Auto-disable threshold. After this many consecutive errors, the
/// watcher is paused (`enabled=false`) and a `[watcher-auto-disabled:...]`
/// system message lands in the owning agent's inbox. Distinct prefix
/// from `[trigger:watcher:...]` so the NORMS reply rule doesn't fire on
/// it (this is a notification, not a trigger to respond to).
const AUTO_DISABLE_THRESHOLD: u32 = 20;

/// Tight-loop detector: if `interval_seconds=0` AND the previous run took
/// less than this, sleep this long before reissuing. Stops a misconfigured
/// continuous-mode watcher (poll_command that fails fast locally without
/// hitting the network — wrong URL, broken curl flag) from hammering Saturn
/// at hundreds of Hz. Upstream rate limits aren't the circuit breaker
/// when no upstream is reached.
const TIGHT_LOOP_FLOOR: Duration = Duration::from_millis(100);

/// Maximum backoff cap on consecutive errors. The exponential `base * 2^N`
/// climbs fast — N=10 with base=1 already wants 1024s, well past the cap.
/// 5 minutes is the spec value; agents shouldn't be locked out longer
/// without an explicit re-enable.
const ERROR_BACKOFF_CAP_SECS: u32 = 300;

/// Cap on N before computing `2^N`. `2^16 = 65536`, which any reasonable
/// `base * 2^N` already saturates well past `ERROR_BACKOFF_CAP_SECS`.
/// Bounding N keeps `2^N` from overflowing u32 even though we use
/// `saturating_mul` on the multiplication itself.
const BACKOFF_N_CAP: u32 = 16;

// `handle_fire` collects the post-poll-fire side effects (overflow file
// write + template substitution + inbox enqueue + events). The argument
// list is wide because each piece is genuinely needed at once and
// bundling into a struct would require constructing it inline at the
// single call site for no readability win.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_fire(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    config: &Arc<Config>,
    watcher: &Integration,
    target_id: &str,
    cfg: &WatcherConfig,
    workspace_dir: Option<&std::path::Path>,
    stdout: Vec<u8>,
    now_secs: i64,
    duration_ms: i64,
    credentials: &[(String, String)],
) {
    let stdout_str = String::from_utf8_lossy(&stdout).to_string();
    // Credential scrub applied to the diag-only path. The agent-facing
    // trigger prompt (built from `stdout_str` below) and the overflow file
    // are deliberately NOT scrubbed — those are the agent's own data
    // surfaces, distinct from the canvas-wide `list_watchers` surface that
    // exposes `last_poll_output` to every agent.
    let truncated_for_diag = diag::truncate_for_diag(&stdout, credentials);

    // Write FULL stdout (uncapped) to the overflow file at
    // /workspace/agents/<agent>/.watcher/<integration_id>.last_output
    // so the agent can `read_file` it for the full payload when the
    // inline-truncated head isn't enough. Best-effort — failure logs
    // but doesn't suppress the fire (fire-and-warn beats fire-with-
    // missing-overflow-and-also-no-message).
    let overflow_path: Option<String> = match workspace_dir {
        Some(ws) => {
            let watcher_dir = ws.join(".watcher");
            match crate::workspace::ensure_agent_owned_dir(
                &watcher_dir,
                config.tools.bash.user.as_deref(),
            ) {
                Ok(()) => {
                    let path = watcher_dir.join(format!("{}.last_output", watcher.id));
                    if let Err(e) = std::fs::write(&path, &stdout) {
                        warn!(
                            integration_id = %watcher.id,
                            path = %path.display(),
                            error = %e,
                            "watcher: overflow file write failed; agent will only see \
                             inline-truncated stdout"
                        );
                        None
                    } else {
                        // Best-effort chown so the agent user can read
                        // the file via the read_file tool. Same
                        // pattern as the workspace-dir creation. If
                        // chown fails, the file is still readable by
                        // root in tests; in Docker the agent might hit
                        // permission errors but the message still
                        // includes the inline head.
                        if let Some(user) = config.tools.bash.user.as_deref() {
                            let _ = std::process::Command::new("chown")
                                .arg(format!("{}:{}", user, user))
                                .arg(&path)
                                .status();
                        }
                        Some(path.to_string_lossy().to_string())
                    }
                }
                Err(e) => {
                    warn!(
                        integration_id = %watcher.id,
                        error = %e,
                        "watcher: failed to ensure .watcher dir; skipping overflow file"
                    );
                    None
                }
            }
        }
        None => None, // legacy non-isolated workspace — no overflow file
    };

    // Inline-truncate stdout for the message body. If we have an overflow
    // path, point the agent at it for the rest of the payload.
    let inline = if stdout_str.len() > STDOUT_INLINE_CAP {
        let boundary = stdout_str
            .char_indices()
            .nth(STDOUT_INLINE_CAP)
            .map(|(i, _)| i)
            .unwrap_or(stdout_str.len());
        let head = &stdout_str[..boundary];
        match overflow_path.as_deref() {
            Some(p) => format!(
                "{}…\n[stdout truncated to {}B inline. Full payload at {} — call \
                 `read_file` if you need the rest.]",
                head, STDOUT_INLINE_CAP, p
            ),
            None => format!(
                "{}…\n[stdout truncated to {}B inline; overflow file unavailable \
                 (no per-agent workspace).]",
                head, STDOUT_INLINE_CAP
            ),
        }
    } else {
        stdout_str
    };

    // Substitute the five `on_fire_message` template placeholders, then
    // auto-prepend the `[trigger:watcher:<id>]` line so the NORMS reply
    // rule can detect the turn provenance even when the agent's template
    // doesn't include the prefix manually.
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
    // Prefix construction lives in `events::build_trigger_prefix` — shared
    // with the scheduler and webhook paths so the NORMS reply-rule has a
    // single detection surface.
    let payload = {
        let mut p = events::build_trigger_prefix(&watcher.kind, &watcher.id);
        p.push_str(&body);
        p
    };

    let sender = MessageSender::System;
    match db::create_message(
        pool,
        &sender,
        target_id,
        MessageType::System,
        None, // triggers cross workstreams
        &payload,
        None,
        None,
    )
    .await
    {
        Ok(msg) => {
            events::emit(
                events,
                SystemEvent::MessageSent {
                    id: msg.id,
                    sender: sender.clone(),
                    to: target_id.to_string(),
                    msg_type: MessageType::System.as_str().to_string(),
                    payload: msg.payload,
                    created_at: msg.created_at,
                    workstream: None,
                    attachments: vec![],
                },
            );
            let preview = if payload.len() > 80 {
                let boundary = payload
                    .char_indices()
                    .nth(80)
                    .map(|(i, _)| i)
                    .unwrap_or(payload.len());
                format!("{}…", &payload[..boundary])
            } else {
                payload.clone()
            };
            events::emit(
                events,
                SystemEvent::TriggerFired {
                    integration_id: watcher.id.clone(),
                    agent_id: target_id.to_string(),
                    kind: watcher.kind.clone(),
                    at: now_secs,
                    message_preview: preview,
                },
            );
            info!(
                integration_id = %watcher.id,
                agent_id = %target_id,
                "watcher: fired"
            );
        }
        Err(e) => warn!(
            integration_id = %watcher.id,
            target_id = %target_id,
            error = %e,
            "watcher: failed to enqueue trigger message"
        ),
    }

    let next_fire_at = compute_next_no_fire(cfg, now_secs);
    // Failure here is dangerous: the inbox message + events already
    // landed, so if we don't advance `next_fire_at` the next tick
    // re-fires and the user gets a duplicate alert. We log loudly so
    // operators can correlate, but don't retry — transient SQLite
    // errors are rare and a retry loop here risks worse cascading
    // failures. Operator response: investigate the DB; the duplicate
    // fire is the cheaper failure mode.
    // Success resets `consecutive_errors` to 0 but preserves `last_errors`
    // (sliding window across streaks).
    let preserved_last_errors = vec_to_json_array(&cfg.last_errors);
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
            output: Some(&truncated_for_diag),
            duration_ms: Some(duration_ms),
        },
        "watcher: post-fire DB UPDATE failed; next tick may re-fire (duplicate alert)",
    )
    .await;
}

/// Substitute `on_fire_message` placeholders. Five supported:
///   {stdout}        → inline-truncated stdout (with overflow-file hint)
///   {timestamp}     → ISO 8601 UTC of fire time
///   {watcher_name}  → watcher.title
///   {watcher_id}    → integration.id
///   {overflow_path} → absolute path to the overflow file, or
///                     `<no overflow file>` when workspace dir is unset
///
/// Unknown placeholders pass through verbatim — agents can write `{foo}`
/// in messages without it disappearing. The runtime auto-prepends the
/// `[trigger:watcher:<id>]` line at the call site, so templates don't
/// need to (and shouldn't, to avoid double-prefixing).
fn render_on_fire_template(
    template: &str,
    stdout: &str,
    timestamp: &str,
    watcher_name: &str,
    watcher_id: &str,
    overflow_path: Option<&str>,
) -> String {
    let overflow = overflow_path.unwrap_or("<no overflow file>");
    template
        .replace("{stdout}", stdout)
        .replace("{timestamp}", timestamp)
        .replace("{watcher_name}", watcher_name)
        .replace("{watcher_id}", watcher_id)
        .replace("{overflow_path}", overflow)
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
    // Scrub credentials BEFORE truncation + ring-push so secret bytes never
    // reach `last_errors`. `diag_output` is already scrubbed by the caller
    // (via combine_stdio_for_diag); this scrub covers the stderr_summary
    // path that wasn't routed through truncate_for_diag.
    let scrubbed_summary = diag::scrub_credentials_str(&stderr_summary, credentials);
    let truncated = truncate_stderr_entry(&scrubbed_summary);

    // Append to the 5-entry FIFO ring. New entries land at the back;
    // oldest gets dropped from the front when length exceeds the cap.
    // We don't reset on success elsewhere — `last_errors` is a sliding
    // window across streaks, distinct from `consecutive_errors`.
    let mut new_last_errors: Vec<String> = cfg.last_errors.clone();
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

    // Auto-disable side-effect: post a system notification to the owning
    // agent so they can debug + re-enable. Distinct prefix from
    // `[trigger:watcher:...]` so the NORMS reply rule doesn't fire on
    // it (this is a notification, not a trigger to respond to).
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

/// Truncate a stderr summary to `STDERR_ENTRY_CAP` chars at a UTF-8
/// boundary. Pulled out of `handle_error` to keep that fn readable now
/// that it has more state to manage.
fn truncate_stderr_entry(s: &str) -> String {
    if s.len() <= STDERR_ENTRY_CAP {
        return s.to_string();
    }
    let boundary = s
        .char_indices()
        .nth(STDERR_ENTRY_CAP)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    format!("{}…", &s[..boundary])
}

/// Post a `[watcher-auto-disabled:<id>]` system message to the watcher's
/// owning agent. Best-effort — caller logs on failure but doesn't retry.
async fn post_auto_disable_notification(
    pool: &SqlitePool,
    integration_id: &str,
    last_error: &str,
) -> Result<(), sqlx::Error> {
    let Some(integration) = db::get_integration(pool, integration_id).await? else {
        return Ok(()); // already deleted between the UPDATE and now; nothing to notify
    };
    // Owning agent: in v1 (self_only) the creator IS the only attached
    // agent. Use creator if kind=agent, else fall back to first attached.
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

    let payload = format!(
        "[watcher-auto-disabled:{id}] Watcher '{name}' was auto-disabled after {n} \
         consecutive failures. Last error: {err} \
         \n\nDiagnose, fix the upstream issue, and call \
         `update_watcher(integration_id=\"{id}\", enabled=true)` once ready. The next \
         attempt will run on the dispatcher's next tick after re-enable.",
        id = integration_id,
        name = integration.title,
        n = AUTO_DISABLE_THRESHOLD,
        err = last_error
    );

    db::create_message(
        pool,
        &MessageSender::System,
        &target_id,
        MessageType::System,
        None,
        &payload,
        None,
        None,
    )
    .await?;
    Ok(())
}

/// Saturating-add the error counter so a long string of failures doesn't
/// wrap. The value is intended to drive exponential backoff and auto-disable
/// at 20 once that policy lands.
pub(super) fn cfg_consecutive_after_error(prev: u32) -> u32 {
    prev.saturating_add(1)
}

/// `next_fire_at` after a non-error poll (fire or empty stdout).
/// Continuous mode: now (immediately reissue). Interval mode: now +
/// interval_seconds. Tight-loop detector handles the actual wait inside
/// the spawned task, not here.
pub(super) fn compute_next_no_fire(cfg: &WatcherConfig, now_secs: i64) -> i64 {
    if cfg.interval_seconds == 0 {
        now_secs
    } else {
        now_secs + cfg.interval_seconds as i64
    }
}

/// `next_fire_at` after an error: exponential backoff
/// `max(interval_seconds, 1) * 2^N min 300s`, where N is the
/// post-increment `consecutive_errors`. `saturating_mul` + N-cap
/// prevents overflow even after long failure streaks. With base=1 and
/// N=10 the raw value would be 1024s; the cap pulls it back to 300s.
fn compute_next_on_error(cfg: &WatcherConfig, new_err_count: u32, now_secs: i64) -> i64 {
    let base = cfg.interval_seconds.max(1);
    let n = new_err_count.min(BACKOFF_N_CAP);
    let factor = 1u32.checked_shl(n).unwrap_or(u32::MAX);
    let backoff = base.saturating_mul(factor).min(ERROR_BACKOFF_CAP_SECS);
    now_secs + backoff as i64
}

/// Sleep `TIGHT_LOOP_FLOOR` if continuous-mode and the run was suspiciously
/// fast. Prevents a mis-configured poll_command (typo'd URL, fail-fast
/// curl flag) from spawning subprocesses at >50Hz.
pub(super) async fn apply_tight_loop_floor(cfg: &WatcherConfig, elapsed: Duration) {
    if cfg.interval_seconds == 0 && elapsed < TIGHT_LOOP_FLOOR {
        tokio::time::sleep(TIGHT_LOOP_FLOOR).await;
    }
}

/// Truncate stderr (lossy-decoded) to a single-line summary including the
/// exit code so `last_errors` debugging is meaningful without dumping a
/// page of output.
pub(super) fn summarize_stderr(stderr: &[u8], exit_code: i32) -> String {
    let s = String::from_utf8_lossy(stderr);
    let trimmed = s.trim();
    let head: String = trimmed.chars().take(200).collect();
    if trimmed.is_empty() {
        format!("exit {} (no stderr)", exit_code)
    } else {
        format!("exit {}: {}", exit_code, head)
    }
}

/// Skip-and-advance helper used when no live target exists (no attached
/// agent or the only attached agent is terminated, or its workspace
/// hasn't been provisioned yet). Doesn't touch the error counter — this
/// isn't the watcher's fault.
pub(super) async fn advance_no_target(
    pool: &SqlitePool,
    integration_id: &str,
    cfg: &WatcherConfig,
) {
    let now_secs = chrono::Utc::now().timestamp();
    let next_fire_at = compute_next_no_fire(cfg, now_secs);
    apply_poll_outcome(
        pool,
        integration_id,
        next_fire_at,
        None,
        now_secs,
        cfg.consecutive_errors,
        &vec_to_json_array(&cfg.last_errors),
        None,
        &db::WatcherPollDiag {
            outcome: "skipped_no_target",
            output: None,
            duration_ms: None,
        },
        "watcher: failed to advance state after skip-no-target",
    )
    .await;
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
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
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
        let s = summarize_stderr(b"connection refused\n", 7);
        assert!(s.contains("exit 7"));
        assert!(s.contains("connection refused"));
    }

    #[test]
    fn summarize_stderr_handles_empty_output() {
        let s = summarize_stderr(b"", 1);
        assert_eq!(s, "exit 1 (no stderr)");
    }

    #[test]
    fn summarize_stderr_truncates_long_output() {
        let big = "x".repeat(1_000);
        let s = summarize_stderr(big.as_bytes(), 2);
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
    fn render_on_fire_template_passes_unknown_placeholders_through() {
        // Agents writing `{foo}` in their template (not one of the 5
        // recognized placeholders) should see it land literally rather
        // than empty-stringed. Otherwise the agent's intended literal
        // text disappears silently.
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

    /// Regression for the `handle_error → stderr_summary scrub → last_errors
    /// ring` path. A poll_command writing the credential to stderr
    /// (`>&2 echo $TOKEN`, `curl -v` showing Authorization headers) lands
    /// in `summarize_stderr`'s output. The scrub MUST run before
    /// `truncate_stderr_entry` pushes the entry into the persisted ring.
    /// Locks the shape used inside `handle_error`.
    #[test]
    fn stderr_summary_to_last_errors_ring_is_scrubbed() {
        let creds = vec![("BOT_TOKEN".to_string(), "12345:secret-token".to_string())];
        let raw_stderr = b"curl failed: Bearer 12345:secret-token rejected by upstream";
        let summary = summarize_stderr(raw_stderr, 22);
        // Sanity: credential is present in the summary pre-scrub.
        assert!(summary.contains("12345:secret-token"));

        // The exact flow inside handle_error: scrub, then truncate-for-ring.
        let scrubbed = diag::scrub_credentials_str(&summary, &creds);
        let ring_entry = truncate_stderr_entry(&scrubbed);

        assert!(ring_entry.contains("[REDACTED:BOT_TOKEN]"));
        assert!(!ring_entry.contains("12345:secret-token"));
    }
}
