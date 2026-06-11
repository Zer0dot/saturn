//! Watcher runtime — agent-defined polling primitive.
//!
//! Solves the gap left by schedules / webhooks / MCP push-notifications:
//! "wake the agent when something happens out there, cheaply." The agent
//! owns a `poll_command`; Saturn owns the schedule, sandbox, output capture,
//! and the fire-on-non-empty-stdout gate. Empty stdout = no fire = no LLM
//! cost. Combined with `interval_seconds=0` (continuous long-poll mode),
//! this lands chat-style triggers (Telegram, Slack-without-MCP, etc.) at
//! sub-3-second end-to-end latency without burning tokens during idle.
//!
//! ## Tick model
//!
//! `WatcherRuntime::tick` is called from the dispatcher loop alongside
//! `scheduler::tick`. The tick fn:
//! 1. Lists watchers with `next_fire_at <= now` AND `enabled = true`
//!    (filter at the SQL level via `db::list_due_watchers`).
//! 2. For each, checks the in-memory `in_flight` set. If already running,
//!    skips this tick (overlap-skip semantics — no concurrent-poll
//!    pile-up under sustained slowness).
//! 3. Otherwise inserts the id into `in_flight` and **spawns** a tokio
//!    task running `run_watcher_poll`. The tick fn returns immediately;
//!    the dispatcher continues to its next steps (auto-terminate,
//!    dispatch, etc.) without waiting on the poll itself, which can take
//!    tens of seconds for HTTP long-polls.
//!
//! ## In-memory state
//!
//! `in_flight: Arc<Mutex<HashSet<String>>>` — `integration_id`s of polls
//! currently executing. Set on spawn, cleared on completion (in a
//! `tokio::spawn` finalizer). In-memory only because crash recovery is
//! automatic: on restart, any due watchers reappear in `list_due_watchers`
//! and the first tick spawns fresh polls. No DB-backed `is_running` flag
//! to risk going stale across crashes.

use crate::api::integrations::{HttpPollConfig, WatcherConfig, WatcherRequest};
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, Integration, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::tools::oneshot::{run_oneshot, OneshotError, OneshotOpts};
use crate::tools::sandbox::SandboxPolicy;
use chrono::TimeZone;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};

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

/// Cap for `last_poll_output` (a per-poll diagnostic stored in the watcher
/// config so agents can self-diagnose silent stalls via `list_watchers`).
/// 2 KiB head — enough for a Telegram `getUpdates` body or a few non-fire
/// status lines, small enough not to bloat the integration row.
const LAST_POLL_OUTPUT_CAP: usize = 2048;

/// Pre-scrub byte cap. Bounds the worst-case CPU work of the credential
/// scrub when an adversarial `poll_command` spews MBs (e.g. `yes | head -c 100M`)
/// — `scrub_credentials_str` is O(n*m) per credential. 256 KiB is far above
/// any realistic poll output (Telegram getUpdates tops out ~50 KiB; webhook
/// echoes are smaller) but still safely above the largest plausible single
/// credential, so a credential straddling the byte boundary can't leak
/// through partial-replace.
const MAX_SCRUB_INPUT_BYTES: usize = 256 * 1024;

/// Minimum credential length we'll scrub. Real secrets (Telegram bot tokens,
/// OpenAI keys, GitHub PATs) are 30+ chars; an operator who configures a
/// 7-char "credential" almost certainly typed something wrong, and scrubbing
/// short common-English-word values (`"the"`, `"and"`, `"api"`) would mass-
/// replace and garble the entire diagnostic output. 8 is a safe floor:
/// shorter than any legit modern secret, longer than common english tokens.
const MIN_SCRUB_PLAINTEXT_LEN: usize = 8;

/// Replace each injected credential plaintext with `[REDACTED:<env_name>]`
/// in a string before it lands in a persisted diagnostic field (last_poll_output,
/// last_errors). The watcher injects decrypted credentials as env vars at poll
/// time; an agent's `poll_command="printenv"` (or any script that echoes its
/// env) would otherwise land the plaintext in `integrations.config` — visible
/// across the canvas via `list_watchers`. Literal `str::replace`, no regex.
///
/// Defensive properties:
/// - Skips credentials shorter than `MIN_SCRUB_PLAINTEXT_LEN` (see above).
/// - Sorts credentials by length descending so a credential that is a strict
///   prefix of another (vanishingly unlikely with real secrets, but possible
///   with operator-misconfigured values) doesn't partial-redact the longer one.
fn scrub_credentials_str(s: &str, credentials: &[(String, String)]) -> String {
    if credentials.is_empty() {
        return s.to_string();
    }
    // Sort by plaintext length descending. If credentials A="prefix-secret"
    // and B="prefix" both exist, processing A first replaces the whole
    // longer match; processing B first would replace only "prefix" inside A
    // and leave "-secret" leaking.
    let mut sorted: Vec<&(String, String)> = credentials.iter().collect();
    sorted.sort_by_key(|(_, plain)| std::cmp::Reverse(plain.len()));
    let mut out = s.to_string();
    for (name, plain) in sorted {
        if plain.len() < MIN_SCRUB_PLAINTEXT_LEN {
            continue;
        }
        out = out.replace(plain.as_str(), &format!("[REDACTED:{}]", name));
    }
    out
}

/// Cap raw bytes at `MAX_SCRUB_INPUT_BYTES` before utf8-lossy conversion.
/// Bounds the pre-scrub CPU work of [`truncate_for_diag`] when an adversarial
/// poll_command spews megabytes. Extracted so the cap-firing behavior is
/// directly unit-testable (the post-truncate `LAST_POLL_OUTPUT_CAP` would
/// hide whether the byte cap actually fired).
fn cap_and_lossy(bytes: &[u8]) -> String {
    let capped = &bytes[..bytes.len().min(MAX_SCRUB_INPUT_BYTES)];
    String::from_utf8_lossy(capped).into_owned()
}

/// Truncate a captured byte stream (typically stdout) for the `last_poll_output`
/// diagnostic field. Scrubs injected credential plaintext BEFORE truncation so
/// secret bytes never reach the DB column. Lossy UTF-8 conversion + head-truncate
/// to `LAST_POLL_OUTPUT_CAP` with an explicit `... [truncated]` marker so agents
/// reading via `list_watchers` can tell the cap was hit. Pass `&[]` when no
/// credentials are in scope (e.g. early credential-resolution failure paths).
///
/// Two guards beyond the obvious truncate:
///
/// 1. Cap raw bytes at `MAX_SCRUB_INPUT_BYTES` (via [`cap_and_lossy`]) so an
///    adversarial multi-MB poll output doesn't pin the scrub for seconds.
/// 2. Walk back from `LAST_POLL_OUTPUT_CAP` to the nearest UTF-8 char boundary
///    before slicing. Lossy conversion produces valid UTF-8 but multi-byte chars
///    (CJK, emoji, even the `U+FFFD` replacement = 3 bytes) can straddle the
///    cap and `&s[..CAP]` would panic on a non-boundary index.
fn truncate_for_diag(bytes: &[u8], credentials: &[(String, String)]) -> String {
    let lossy = cap_and_lossy(bytes);
    let s = scrub_credentials_str(&lossy, credentials);
    if s.len() <= LAST_POLL_OUTPUT_CAP {
        return s;
    }
    let mut boundary = LAST_POLL_OUTPUT_CAP;
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let mut head = s[..boundary].to_string();
    head.push_str("\n... [truncated]");
    head
}

/// Combine stdout + stderr for an error-outcome `last_poll_output` so the
/// agent sees both streams (a script may write progress to stdout and the
/// failure reason to stderr). Each section is labeled and head-truncated,
/// with credential plaintext scrubbed before truncation.
fn combine_stdio_for_diag(
    stdout: &[u8],
    stderr: &[u8],
    credentials: &[(String, String)],
) -> String {
    let so = truncate_for_diag(stdout, credentials);
    let se = truncate_for_diag(stderr, credentials);
    format!("--- stdout ---\n{}\n--- stderr ---\n{}", so, se)
}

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

/// Seed `next_fire_at = now()` for the given watcher if (and only if)
/// every entry in its `credential_refs` resolves to an existing
/// credential. Used after credential-collection callbacks complete to
/// gate the runtime from polling a watcher whose credentials haven't
/// all landed yet.
///
/// Returns `Ok(true)` if the seed happened, `Ok(false)` if at least one
/// credential is still missing (or if the watcher already had a
/// `next_fire_at` set, or wasn't kind=watcher). Idempotent.
///
/// Called from `handle_callback_response`:
/// - on `mcp_credential` last-of-batch: scans every dependent watcher.
/// - on `watcher_credential` last-of-batch: invoked for the specific
///   watcher that just got its last own-credential.
pub async fn seed_if_credentials_ready(
    pool: &SqlitePool,
    watcher_integration_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(integration) = db::get_integration(pool, watcher_integration_id).await? else {
        return Ok(false);
    };
    if integration.kind != "watcher" {
        return Ok(false);
    }
    if integration.next_fire_at.is_some() {
        // Already seeded; idempotent no-op.
        return Ok(false);
    }
    let Ok(cfg) = serde_json::from_value::<WatcherConfig>(integration.config.clone()) else {
        return Ok(false);
    };
    if !cfg.enabled {
        return Ok(false);
    }
    for cref in &cfg.credential_refs {
        let exists = db::get_encrypted_credential_by_name(pool, &cref.source_credential_name)
            .await?
            .is_some();
        if !exists {
            return Ok(false);
        }
    }
    let now_secs = chrono::Utc::now().timestamp();
    db::set_integration_next_fire_at(pool, watcher_integration_id, now_secs).await?;
    Ok(true)
}

/// Find every kind=watcher integration whose credential_refs reference
/// any credential under `mcp:<mcp_integration_id>:*`. Used after an
/// MCP credential lands to identify which watchers might now be ready
/// for `seed_if_credentials_ready`. Returns integration IDs.
pub async fn watchers_dependent_on_mcp(
    pool: &SqlitePool,
    mcp_integration_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    // SQLite json_each produces one row per credential_refs element.
    // We filter on the source_credential_name prefix matching this
    // MCP's namespace. Returns unique integration ids.
    let prefix = format!("mcp:{}:", mcp_integration_id);
    let pattern = format!("{}%", prefix);
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT i.id FROM integrations i, json_each(i.config, '$.credential_refs') je \
         WHERE i.kind = 'watcher' \
           AND i.next_fire_at IS NULL \
           AND json_extract(je.value, '$.source_credential_name') LIKE ?",
    )
    .bind(pattern)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// RAII guard: ensures the `in_flight` slot for a watcher is cleared
/// even if `run_watcher_poll` panics. Without this, a panic anywhere
/// inside the spawned task would leave the watcher permanently marked
/// in-flight and silently dark — subsequent ticks would skip it forever
/// with no error signal. The Drop impl runs during unwind, including on
/// panic; mutex-poisoning is recovered via `into_inner` since the slot
/// owner ID is the only state and a stale `HashSet` write is harmless.
struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    cancels: Arc<Mutex<HashMap<String, AbortHandle>>>,
    id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        match self.in_flight.lock() {
            Ok(mut g) => {
                g.remove(&self.id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(&self.id);
            }
        }
        // Drop our abort handle too: the poll is finishing, so it's stale.
        match self.cancels.lock() {
            Ok(mut g) => {
                g.remove(&self.id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(&self.id);
            }
        }
    }
}

/// Register a poll task's abort handle so `WatcherRuntime::cancel` can reach
/// it. Skips registration when the task has ALREADY finished: on the
/// multi-threaded runtime a fast poll can complete on another worker before
/// this runs, and its `InFlightGuard` (which removes the entry) then has
/// nothing to remove — inserting afterward would leak a stale handle for a
/// watcher that never repolls. Holding the lock across the `is_finished` check
/// closes the window: a task is only marked finished after its guard's removal
/// runs, and that removal contends for this same lock.
fn register_poll_abort(
    cancels: &Arc<Mutex<HashMap<String, AbortHandle>>>,
    id: String,
    handle: AbortHandle,
) {
    let mut guard = match cancels.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !handle.is_finished() {
        guard.insert(id, handle);
    }
}

/// Public-facing state for the watcher event loop. Cheap to clone — only
/// the in-flight tracker is shared.
#[derive(Clone)]
pub struct WatcherRuntime {
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// `integration_id` → abort handle for that watcher's currently in-flight
    /// poll task. Lets `cancel` abort a running poll the instant its watcher is
    /// deleted; aborting drops the poll's `run_oneshot` future, whose
    /// group-kill guard then reaps the whole subprocess tree. Best-effort: a
    /// stale handle (poll already finished) aborts nothing. Cleared by
    /// `InFlightGuard` on completion; `register_poll_abort` additionally skips
    /// registering an already-finished task, so the map holds only genuinely
    /// in-flight polls (no stale entries for watchers that never repoll).
    cancels: Arc<Mutex<HashMap<String, AbortHandle>>>,
}

impl WatcherRuntime {
    pub fn new() -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Abort the in-flight poll for `integration_id`, if any, and forget it.
    /// Idempotent — a no-op when nothing is in flight. Called from the watcher
    /// delete paths so a deleted watcher's subprocess tree dies immediately
    /// rather than after `timeout_seconds`.
    pub fn cancel(&self, integration_id: &str) {
        let handle = {
            let mut guard = match self.cancels.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.remove(integration_id)
        };
        if let Some(h) = handle {
            h.abort();
        }
    }

    /// Run one watcher tick. Spawns per-watcher poll tasks for due rows
    /// and returns the count spawned. Errors during a single watcher's
    /// processing are logged and skipped so one bad row can't take down
    /// the whole tick.
    pub async fn tick(
        &self,
        pool: &SqlitePool,
        events: &broadcast::Sender<SystemEvent>,
        config: &Arc<Config>,
        sandbox: &Arc<SandboxPolicy>,
        credential_key: &Arc<CredentialKey>,
    ) -> Result<usize, sqlx::Error> {
        let now_secs = chrono::Utc::now().timestamp();
        let due = db::list_due_watchers(pool, now_secs).await?;
        if due.is_empty() {
            return Ok(0);
        }

        let mut spawned = 0usize;
        for watcher in due {
            // Overlap-skip: if a previous poll for this watcher is still
            // in flight, don't spawn a second one. `HashSet::insert`
            // returns false when the key was already present.
            let inserted = {
                let mut guard = self.in_flight.lock().unwrap();
                guard.insert(watcher.id.clone())
            };
            if !inserted {
                debug!(
                    integration_id = %watcher.id,
                    "watcher tick: skip — previous poll still in flight"
                );
                continue;
            }

            // Spawn the poll. `InFlightGuard` clears the slot on Drop,
            // so the cleanup runs even if `run_watcher_poll` panics —
            // critical because a leaked slot makes the watcher silently
            // dark forever (subsequent ticks see "still in flight" and
            // skip with no error signal).
            let pool = pool.clone();
            let events = events.clone();
            let config = config.clone();
            let sandbox = sandbox.clone();
            let credential_key = credential_key.clone();
            let in_flight = self.in_flight.clone();
            let cancels = self.cancels.clone();
            let watcher_id = watcher.id.clone();
            let cancel_key = watcher.id.clone();
            let join = tokio::spawn(async move {
                let _guard = InFlightGuard {
                    in_flight,
                    cancels,
                    id: watcher_id,
                };
                run_watcher_poll(&pool, &events, &config, &sandbox, &credential_key, watcher).await;
                // _guard drops here on success; on panic, the unwind
                // also runs Drop. Either way the slot + cancel handle clear.
            });
            // Register the abort handle so `cancel` can reach this poll on
            // delete.
            register_poll_abort(&self.cancels, cancel_key, join.abort_handle());
            spawned += 1;
        }
        Ok(spawned)
    }
}

impl Default for WatcherRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// Run one watcher poll end-to-end. Resolves the agent + workspace,
/// invokes `run_oneshot`, decides fire/no-fire, writes the post-poll
/// state, enqueues the inbox message and emits events when fired.
async fn run_watcher_poll(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    config: &Arc<Config>,
    sandbox: &Arc<SandboxPolicy>,
    credential_key: &Arc<CredentialKey>,
    watcher: Integration,
) {
    // Capture the wall-clock once per poll so every state-write path
    // records the same timestamp. Without this the credential-error
    // paths and the post-run path each call `Utc::now()` independently
    // and drift across a single poll if multiple credentials fail.
    // The `Instant`/`elapsed` tracking around `run_oneshot` is separate
    // and intentionally remains live (it measures real run duration).
    let now_secs = chrono::Utc::now().timestamp();
    let cfg: WatcherConfig = match serde_json::from_value(watcher.config.clone()) {
        Ok(c) => c,
        Err(e) => {
            warn!(
                integration_id = %watcher.id,
                error = %e,
                "watcher: config parse failed; cannot poll"
            );
            // Bump next_fire_at far enough that we don't busy-loop on the
            // bad row; operators can fix the config and reset.
            if let Err(db_err) = db::update_watcher_after_poll(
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
            )
            .await
            {
                warn!(
                    integration_id = %watcher.id,
                    error = %db_err,
                    "watcher: failed to record config-parse error"
                );
            }
            return;
        }
    };

    // Resolve attached agents. A watcher with `scope=self_only` (the
    // default) has exactly one. We pick the first non-terminated agent;
    // if none, skip-and-advance so we don't busy-loop on an orphan.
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

    // Resolve workspace dir: per-agent if isolation is enabled, else None
    // (the bash tool's fallback chain handles legacy shared workspace).
    let workspace_dir: Option<PathBuf> = if config.workspace.enabled {
        let dir = PathBuf::from(&config.workspace.root)
            .join("agents")
            .join(&target.id);
        if !dir.exists() {
            // Don't auto-create here — the agent's own dispatch path is
            // responsible for that. If the dir is missing the agent
            // hasn't been dispatched yet; we'd be running poll commands
            // in a phantom location. Skip-and-advance instead.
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

    // Decrypt credential_refs and build the spawn env. We own the
    // plaintext values for the duration of this fn (the borrows in
    // `extra_env` reference these owned strings) — they drop with the
    // task. Failure to decrypt any single credential aborts the poll
    // and surfaces as an error in last_errors so the agent can debug.
    let mut credential_plaintext: Vec<(String, String)> =
        Vec::with_capacity(cfg.credential_refs.len());
    for cref in &cfg.credential_refs {
        // Resolve id-first (the stable link), falling back to the legacy
        // name for refs the startup reconcile hasn't backfilled yet.
        let lookup = match &cref.source_credential_id {
            Some(id) => match db::get_encrypted_credential_by_id(pool, id).await {
                Ok(Some(blob)) => Ok(Some(blob)),
                Ok(None) => {
                    db::get_encrypted_credential_by_name(pool, &cref.source_credential_name).await
                }
                Err(e) => Err(e),
            },
            None => db::get_encrypted_credential_by_name(pool, &cref.source_credential_name).await,
        };
        match lookup {
            Ok(Some(blob)) => match crate::credentials::decrypt(credential_key, &blob) {
                Ok(plain) => credential_plaintext.push((cref.name.clone(), plain)),
                Err(e) => {
                    let summary = format!(
                        "credential decrypt failed for env var '{}' (source '{}'): {}",
                        cref.name, cref.source_credential_name, e
                    );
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
            },
            Ok(None) => {
                let summary = format!(
                    "credential '{}' not found (referenced by env var '{}'). Source \
                     integration may have been deleted; recreate the watcher with current \
                     references.",
                    cref.source_credential_name, cref.name
                );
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
            Err(e) => {
                warn!(integration_id = %watcher.id, error = %e, "watcher: credential lookup DB error");
                let summary = format!("credential lookup db error: {}", e);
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
        }
    }

    // http_poll mode: Saturn performs the credentialed request in-process so
    // the secret never enters a subprocess argv or /proc/<pid>/environ. Branch
    // here — after credentials are decrypted but before any shell spawns — and
    // hand off to the dedicated runner.
    if let Some(hp) = cfg.http_poll.clone() {
        run_http_poll(
            pool,
            events,
            config,
            sandbox,
            &watcher,
            &target.id,
            &cfg,
            &hp,
            workspace_dir.as_deref(),
            &credential_plaintext,
            now_secs,
        )
        .await;
        return;
    }

    // WATCHER_* metadata + decrypted credentials. Pre-build owned String
    // pairs so all the &str references in extra_env live long enough.
    // Clone-extend so `credential_plaintext` survives for the post-poll
    // diag scrub — the canvas-wide `list_watchers` surface must not leak
    // injected plaintext via `last_poll_output` / `last_errors`.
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
    let result = run_oneshot(OneshotOpts {
        command: &cfg.poll_command,
        timeout: Duration::from_secs(cfg.timeout_seconds.max(1) as u64),
        working_dir: workspace_dir.as_deref(),
        sandbox,
        run_as_user: config.tools.bash.user.as_deref(),
        extra_env: &extra_env,
        stdin: None,
    })
    .await;
    let elapsed = started.elapsed();

    // `now_secs` was captured at the top of the fn so credential-error
    // paths and the post-run path share a single wall-clock reading.
    match result {
        Ok(out) if out.exit_code == 0 && !out.stdout.is_empty() => {
            // Tight-loop detector: only fire path can hit this case
            // (empty stdout / errors are no-fire/error paths). If the
            // user wrote a poll that hits 100% on every reissue, Saturn
            // shouldn't be the bottleneck protecting them.
            apply_tight_loop_floor(&cfg, elapsed).await;
            let duration_ms = elapsed.as_millis() as i64;
            handle_fire(
                pool,
                events,
                config,
                &watcher,
                &target.id,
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
            // Success resets `consecutive_errors` to 0 but preserves
            // `last_errors` as a sliding window across streaks (debugging
            // continuity — agents should still see prior failures even
            // after recovery).
            let preserved_last_errors = vec_to_json_array(&cfg.last_errors);
            let truncated_output = truncate_for_diag(&out.stdout, &credential_plaintext);
            let duration_ms = elapsed.as_millis() as i64;
            if let Err(e) = db::update_watcher_after_poll(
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
            )
            .await
            {
                warn!(
                    integration_id = %watcher.id,
                    error = %e,
                    "watcher: failed to advance state after no-fire poll"
                );
            }
        }
        Ok(out) => {
            // Non-zero exit. Treat as error.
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
    /// Items Saturn should issue the credentialed `ack_request` for (one
    /// request per item). Each item's string/number fields are templated into
    /// the ack request as `{{field}}`.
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
    // Credential is carried url-inline via `{{$credential}}` (already
    // substituted above), so no header auth — pass AuthKind::None. A non-empty
    // body is sent on its own; the request's own Content-Type header (if any)
    // governs, so body_is_json can stay false.
    crate::tools::http_integration::send_guarded_request(
        &url,
        &req.method,
        crate::credentials::AuthKind::None,
        None,
        &headers,
        body,
        false,
        timeout,
    )
    .await
}

/// Run one http_poll watcher poll end-to-end: credentialed fetch in-process →
/// non-credentialed `post_process` shell (response on stdin, NO credential in
/// env) → persist cursor → issue credentialed acks → fire/advance. The token
/// only ever lives on a Rust stack frame, never a subprocess argv or environ —
/// this is the leak fix relative to the legacy `poll_command` mode.
#[allow(clippy::too_many_arguments)]
async fn run_http_poll(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    config: &Arc<Config>,
    sandbox: &Arc<SandboxPolicy>,
    watcher: &Integration,
    target_id: &str,
    cfg: &WatcherConfig,
    hp: &HttpPollConfig,
    workspace_dir: Option<&std::path::Path>,
    credentials: &[(String, String)],
    now_secs: i64,
) {
    // Single credential maps to `{{$credential}}` (v1: single-credential
    // http_poll watchers). None when the watcher polls an unauthenticated URL.
    let credential = credentials.first().map(|(_, v)| v.as_str());
    let cursor = hp.cursor.clone().unwrap_or_default();
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1) as u64);
    let started = Instant::now();

    // 1. Credentialed fetch, in-process.
    let (status, resp_body) =
        match perform_watcher_request(&hp.request, credential, &cursor, None, timeout).await {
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

    // 2. Non-credentialed post_process: response body on stdin, NO credential
    //    in the env. WATCHER_* metadata only.
    let extra_env: Vec<(&str, &str)> = vec![
        ("WATCHER_NAME", watcher.title.as_str()),
        ("WATCHER_ID", watcher.id.as_str()),
    ];
    let pp = run_oneshot(OneshotOpts {
        command: &hp.post_process,
        timeout,
        working_dir: workspace_dir,
        sandbox,
        run_as_user: config.tools.bash.user.as_deref(),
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

    // 4. Persist the advanced cursor (the upstream offset is consumed even when
    //    nothing fires — dropping a stranger's message still advances it).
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

    // 5. Issue credentialed acks (best-effort — a failed ack must never
    //    suppress the fire, mirroring the shell catalog's `|| true`).
    if let Some(ack_req) = &hp.ack_request {
        for item in &result.ack {
            if let Err(e) =
                perform_watcher_request(ack_req, credential, &cursor, Some(item), timeout).await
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
                watcher,
                target_id,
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
            if let Err(e) = db::update_watcher_after_poll(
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
            )
            .await
            {
                warn!(
                    integration_id = %watcher.id,
                    error = %e,
                    "watcher: failed to advance after http_poll no-fire"
                );
            }
        }
    }
}

// `handle_fire` collects the post-poll-fire side effects (overflow file
// write + template substitution + inbox enqueue + events). The argument
// list is wide because each piece is genuinely needed at once and
// bundling into a struct would require constructing it inline at the
// single call site for no readability win.
#[allow(clippy::too_many_arguments)]
async fn handle_fire(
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
    let truncated_for_diag = truncate_for_diag(&stdout, credentials);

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
    if let Err(e) = db::update_watcher_after_poll(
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
    )
    .await
    {
        warn!(
            integration_id = %watcher.id,
            error = %e,
            "watcher: post-fire DB UPDATE failed; next tick may re-fire (duplicate alert)"
        );
    }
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

/// Convert a `Vec<String>` to a JSON array of strings. Used by the
/// watcher state-update paths to serialize the `last_errors` ring
/// buffer into the form `update_watcher_after_poll` expects. Pulled
/// out of three near-identical inline closures.
fn vec_to_json_array(v: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        v.iter()
            .map(|s| serde_json::Value::String(s.clone()))
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_error(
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
    let scrubbed_summary = scrub_credentials_str(&stderr_summary, credentials);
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

    if let Err(e) = db::update_watcher_after_poll(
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
    )
    .await
    {
        warn!(
            integration_id = %integration_id,
            error = %e,
            "watcher: failed to record error state"
        );
    }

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
fn cfg_consecutive_after_error(prev: u32) -> u32 {
    prev.saturating_add(1)
}

/// `next_fire_at` after a non-error poll (fire or empty stdout).
/// Continuous mode: now (immediately reissue). Interval mode: now +
/// interval_seconds. Tight-loop detector handles the actual wait inside
/// the spawned task, not here.
fn compute_next_no_fire(cfg: &WatcherConfig, now_secs: i64) -> i64 {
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
async fn apply_tight_loop_floor(cfg: &WatcherConfig, elapsed: Duration) {
    if cfg.interval_seconds == 0 && elapsed < TIGHT_LOOP_FLOOR {
        tokio::time::sleep(TIGHT_LOOP_FLOOR).await;
    }
}

/// Truncate stderr (lossy-decoded) to a single-line summary including the
/// exit code so `last_errors` debugging is meaningful without dumping a
/// page of output.
fn summarize_stderr(stderr: &[u8], exit_code: i32) -> String {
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
async fn advance_no_target(pool: &SqlitePool, integration_id: &str, cfg: &WatcherConfig) {
    let now_secs = chrono::Utc::now().timestamp();
    let next_fire_at = compute_next_no_fire(cfg, now_secs);
    if let Err(e) = db::update_watcher_after_poll(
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
    )
    .await
    {
        warn!(
            integration_id = %integration_id,
            error = %e,
            "watcher: failed to advance state after skip-no-target"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn cancel_aborts_registered_in_flight_poll() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let rt = WatcherRuntime::new();
        let completed = Arc::new(AtomicBool::new(false));
        let flag = completed.clone();
        let join = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            flag.store(true, Ordering::SeqCst);
        });
        rt.cancels
            .lock()
            .unwrap()
            .insert("w1".to_string(), join.abort_handle());

        rt.cancel("w1");

        // Aborted: awaiting yields a cancelled JoinError, the body never ran,
        // and the registry entry is gone.
        let res = join.await;
        assert!(res.is_err() && res.unwrap_err().is_cancelled());
        assert!(!completed.load(Ordering::SeqCst));
        assert!(rt.cancels.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_unknown_id_is_noop() {
        let rt = WatcherRuntime::new();
        rt.cancel("does-not-exist"); // must not panic
        assert!(rt.cancels.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn register_poll_abort_skips_already_finished_task() {
        // The multi-thread runtime can finish a fast poll before `tick` runs
        // the insert; its guard then removes nothing, so registering the stale
        // handle would leak an entry for a watcher that never repolls.
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let join = tokio::spawn(async {});
        let handle = join.abort_handle();
        join.await.unwrap();
        assert!(handle.is_finished());

        register_poll_abort(&cancels, "w1".to_string(), handle);
        assert!(
            cancels.lock().unwrap().is_empty(),
            "a finished task's handle must not be registered (no stale leak)"
        );
    }

    #[tokio::test]
    async fn register_poll_abort_registers_running_task() {
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let join = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(30)).await });
        register_poll_abort(&cancels, "w1".to_string(), join.abort_handle());
        assert!(
            cancels.lock().unwrap().contains_key("w1"),
            "a running poll's handle must be registered so cancel can reach it"
        );
        join.abort();
    }

    #[tokio::test]
    async fn in_flight_guard_clears_both_maps_on_drop() {
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let join = tokio::spawn(async {});
        in_flight.lock().unwrap().insert("w1".to_string());
        cancels
            .lock()
            .unwrap()
            .insert("w1".to_string(), join.abort_handle());
        {
            let _g = InFlightGuard {
                in_flight: in_flight.clone(),
                cancels: cancels.clone(),
                id: "w1".to_string(),
            };
        }
        assert!(
            in_flight.lock().unwrap().is_empty(),
            "in_flight cleared on drop"
        );
        assert!(
            cancels.lock().unwrap().is_empty(),
            "cancel handle cleared on drop"
        );
        let _ = join.await;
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
    fn watcher_runtime_in_flight_starts_empty() {
        let rt = WatcherRuntime::new();
        assert!(rt.in_flight.lock().unwrap().is_empty());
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

    #[test]
    fn scrub_credentials_str_replaces_known_values_with_redacted_label() {
        let creds = vec![
            ("BOT_TOKEN".to_string(), "12345:abcdef-secret".to_string()),
            ("API_KEY".to_string(), "sk-xyz789".to_string()),
        ];
        let raw = "Headers: Bearer 12345:abcdef-secret\nApi: sk-xyz789\n";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:BOT_TOKEN]"));
        assert!(scrubbed.contains("[REDACTED:API_KEY]"));
        assert!(!scrubbed.contains("12345:abcdef-secret"));
        assert!(!scrubbed.contains("sk-xyz789"));
    }

    #[test]
    fn scrub_credentials_str_is_noop_when_credentials_empty() {
        let raw = "no secrets here";
        let scrubbed = scrub_credentials_str(raw, &[]);
        assert_eq!(scrubbed, raw);
    }

    #[test]
    fn scrub_credentials_str_skips_plaintext_below_min_floor() {
        // Locks `MIN_SCRUB_PLAINTEXT_LEN`: any plaintext shorter than the
        // floor is silently skipped so common english tokens accidentally
        // configured as credentials don't garble natural-language output.
        // Real credentials (30+ chars) are unaffected.
        for short in ["", "a", "abc", "12345", "1234567"] {
            let creds = vec![("KEY".to_string(), short.to_string())];
            let raw = format!("banana split for {} eaters", short);
            let scrubbed = scrub_credentials_str(&raw, &creds);
            assert_eq!(
                scrubbed,
                raw,
                "len-{} plaintext must be skipped",
                short.len()
            );
        }
    }

    #[test]
    fn scrub_credentials_str_scrubs_at_min_floor_length() {
        // Inverse of the skip test: a plaintext at exactly the floor
        // (8 chars) DOES get scrubbed. Locks the boundary so a future
        // tightening (e.g. raising the floor) trips this test.
        let creds = vec![("KEY".to_string(), "ABCDEFGH".to_string())];
        let raw = "found ABCDEFGH in the headers";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:KEY]"));
        assert!(!scrubbed.contains("ABCDEFGH"));
    }

    #[test]
    fn scrub_credentials_str_sorts_by_length_to_avoid_prefix_overlap() {
        // If credential A is a strict prefix of credential B, processing A
        // first would partial-redact B (leaving the B-only suffix exposed).
        // Sort-by-length-desc processes B first → both correctly redacted.
        let creds = vec![
            ("SHORT".to_string(), "prefix-12".to_string()), // 9 chars, prefix
            ("LONG".to_string(), "prefix-12-suffix-secret".to_string()), // 23 chars
        ];
        let raw = "found prefix-12-suffix-secret in the body";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:LONG]"));
        assert!(!scrubbed.contains("prefix-12-suffix-secret"));
        // The standalone shorter credential is also handled correctly when
        // it appears OUTSIDE the longer one's bytes.
        let raw2 = "isolated prefix-12 here, and prefix-12-suffix-secret there";
        let scrubbed2 = scrub_credentials_str(raw2, &creds);
        assert!(scrubbed2.contains("[REDACTED:LONG]"));
        assert!(scrubbed2.contains("[REDACTED:SHORT]"));
    }

    #[test]
    fn truncate_for_diag_scrubs_before_truncating() {
        let creds = vec![("TOKEN".to_string(), "very-secret-value".to_string())];
        let raw = b"echo: very-secret-value";
        let out = truncate_for_diag(raw, &creds);
        assert!(out.contains("[REDACTED:TOKEN]"));
        assert!(!out.contains("very-secret-value"));
    }

    #[test]
    fn truncate_for_diag_preserves_cap_post_scrub() {
        // Long output post-scrub still capped at LAST_POLL_OUTPUT_CAP +
        // a "[truncated]" marker. Locks the head-truncate behavior.
        let big: Vec<u8> = std::iter::repeat_n(b'x', 5000).collect();
        let out = truncate_for_diag(&big, &[]);
        assert!(out.len() <= LAST_POLL_OUTPUT_CAP + "\n... [truncated]".len());
        assert!(out.ends_with("[truncated]"));
    }

    #[test]
    fn combine_stdio_for_diag_scrubs_both_streams() {
        let creds = vec![("TOKEN".to_string(), "leaked-token-123".to_string())];
        let stdout = b"progress: leaked-token-123 working";
        let stderr = b"error: tried leaked-token-123 against API";
        let combined = combine_stdio_for_diag(stdout, stderr, &creds);
        assert!(combined.contains("[REDACTED:TOKEN]"));
        assert!(!combined.contains("leaked-token-123"));
    }

    /// Regression: a multi-byte char (e.g. `U+FFFD` = 3 bytes, or any emoji /
    /// CJK glyph) straddling `LAST_POLL_OUTPUT_CAP` used to panic via
    /// `&s[..CAP]` slicing at a non-char-boundary index. Now walks back to
    /// the nearest valid UTF-8 boundary.
    #[test]
    fn truncate_for_diag_does_not_panic_on_multibyte_char_at_cap_boundary() {
        // Construct input where a 4-byte emoji ("🦀" = 4 bytes) lands so its
        // bytes span byte 2047/2048/2049/2050 of the lossy String.
        let pad = "x".repeat(LAST_POLL_OUTPUT_CAP - 2);
        let mut input = pad.into_bytes();
        input.extend_from_slice("🦀".as_bytes()); // 4 bytes, starts at CAP-2
        input.extend_from_slice(b"trailing");

        let out = truncate_for_diag(&input, &[]);
        assert!(out.len() <= LAST_POLL_OUTPUT_CAP + "\n... [truncated]".len());
        assert!(out.ends_with("[truncated]"));
        // The output must be valid UTF-8 — String guarantees that, but the
        // assertion documents the contract.
        let _ = out.as_str();
    }

    /// Locks `MAX_SCRUB_INPUT_BYTES` directly via the extracted helper.
    /// Previously a `truncate_for_diag` test asserted only the final post-
    /// truncate size, which the pre-fix code also satisfied → didn't lock
    /// the byte-cap regression. Testing `cap_and_lossy` separately observes
    /// the cap firing.
    #[test]
    fn cap_and_lossy_bounds_huge_input_at_max_scrub_input_bytes() {
        let huge: Vec<u8> = std::iter::repeat_n(b'x', 4 * MAX_SCRUB_INPUT_BYTES).collect();
        let out = cap_and_lossy(&huge);
        // Cap enforced — bytes-in is 1 MiB, bytes-out is 256 KiB.
        assert_eq!(out.len(), MAX_SCRUB_INPUT_BYTES);
    }

    #[test]
    fn cap_and_lossy_passes_through_small_input_unchanged() {
        let small = b"hello world";
        let out = cap_and_lossy(small);
        assert_eq!(out.as_bytes(), small);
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
        let scrubbed = scrub_credentials_str(&summary, &creds);
        let ring_entry = truncate_stderr_entry(&scrubbed);

        assert!(ring_entry.contains("[REDACTED:BOT_TOKEN]"));
        assert!(!ring_entry.contains("12345:secret-token"));
    }
}
