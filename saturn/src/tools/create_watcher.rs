//! `create_watcher` agent tool.
//!
//! Lets an agent define a polling primitive: a shell command Saturn runs on
//! a cadence, with the agent woken on non-empty stdout. Sandbox + spawn +
//! timeout flow through `tools::oneshot::run_oneshot`. The watcher row is
//! `kind = 'watcher'`, attached to the caller (self_only in v1), and
//! fired by `WatcherRuntime::tick`.
//!
//! Credentials: two arrays, can be combined.
//! - `env_credentials_to_collect`: Saturn spawns one `ask_user` callback per
//!   entry (purpose `watcher_credential`); the user's plaintext answer is
//!   encrypted and stored under `watcher:<integration_id>:<env_var>`.
//! - `env_credentials_to_reuse`: agent points at a credential already on
//!   one of their attached integrations (currently MCP-only, since HTTP
//!   integrations bind credentials to outgoing requests rather than env
//!   vars). Saturn validates the reference at create time and stores it as
//!   a name-keyed pointer; runtime decrypt happens at poll time.
//!
//! Either way the agent never sees plaintext. The previous "agent-managed
//! credential file" path was removed because the agent has no way to
//! acquire a token without it landing in their context (chat, ask_user,
//! bash output — all leak into the LLM trace).

use super::{ToolContext, ToolResult};
use crate::api::integrations::{CredentialRef, WatcherConfig};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::HashSet;
use tracing::info;

pub(crate) const MAX_TIMEOUT_SECONDS: u32 = 600;

/// Soft cap on env_credentials count so a misbehaving agent can't queue
/// hundreds of ask_user prompts in one tool call.
const MAX_ENV_CREDENTIALS: usize = 16;

pub fn tool() -> Tool {
    Tool::new("create_watcher")
        .with_description(
            "Register a watcher: a polling primitive that wakes you when something happens. \
             Saturn runs `poll_command` in your sandbox on a cadence; exit 0 + non-empty stdout \
             = inbox message, empty stdout = no fire = no LLM cost while idle. \
             \
             **Continuous mode** (`interval_seconds = 0`): re-issues immediately after exit. \
             With a long-poll API (Telegram's `getUpdates?timeout=25`) lands chat alerts at \
             sub-3s latency. \
             \
             **Credentials.** Both arrays optional and combinable. Saturn injects values into \
             the spawn env at poll time; reference by env var name in `poll_command`. \
             - `env_credentials_to_collect: [{name, prompt, where_to_get?}]` — Saturn asks the \
               user once and encrypts the answer for this watcher. \
             - `env_credentials_to_reuse: [{name, from_integration_id, from_env_var?}]` — \
               reuse a credential from an attached MCP/HTTP/watcher integration.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Watcher name (per-agent unique). Used to identify the row in list_watchers / update_watcher / delete_watcher and shown in the visualizer."
                },
                "poll_command": {
                    "type": "string",
                    "description": "Shell command run via `sh -c`. Exit 0 + non-empty stdout = fire. Reference credentials by env var name (e.g. `$TG_TOKEN`)."
                },
                "interval_seconds": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Wall-clock seconds between exits and the next start. **0 = continuous** (re-issue immediately after exit; for HTTP long-polls)."
                },
                "on_fire_message": {
                    "type": "string",
                    "description": "Inbox message body delivered on fire."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600,
                    "description": "Per-poll hard cap (default 60). Long-poll watchers typically set 30+ to cover Telegram's 25s window."
                },
                "description": {
                    "type": "string",
                    "description": "Optional human-readable description for list_watchers display."
                },
                "env_credentials_to_collect": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Env var name the spawned shell sees (e.g. `TG_TOKEN`)." },
                            "prompt": { "type": "string", "description": "Question shown to the user via ask_user." },
                            "where_to_get": { "type": "string", "description": "Optional hint included in the prompt (e.g. `@BotFather`, `https://...`)" }
                        },
                        "required": ["name", "prompt"],
                        "additionalProperties": false
                    },
                    "description": "Credentials to collect from the user via ask_user. Saturn encrypts and stores each; the agent never sees plaintext."
                },
                "env_credentials_to_reuse": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Env var name the spawned shell sees." },
                            "from_integration_id": { "type": "string", "description": "ID of an attached integration (MCP, HTTP, or watcher) to reuse a credential from." },
                            "from_env_var": { "type": "string", "description": "Which credential to reuse: the env var name on an MCP/watcher source. Omit for HTTP sources (they hold a single credential)." }
                        },
                        "required": ["name", "from_integration_id"],
                        "additionalProperties": false
                    },
                    "description": "Reuse a credential already collected on an attached integration (MCP, HTTP, or watcher) instead of re-prompting. Re-links by stable id, so a recreated watcher binds the same credential its companion uses."
                }
            },
            "required": ["name", "poll_command", "interval_seconds", "on_fire_message"],
            "additionalProperties": false
        }))
}

/// One entry in `env_credentials_to_collect`. Captured into a typed
/// struct because we validate + spawn callbacks in two passes (validate
/// all first, then mutate state) — easier with owned values.
struct CollectEntry {
    name: String,
    prompt: String,
    where_to_get: Option<String>,
}

/// One entry in `env_credentials_to_reuse`. After validation we know the
/// credential exists at `source_credential_name`.
struct ReuseEntry {
    name: String,
    source_credential_id: Option<String>,
    source_credential_name: String,
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    // -- Required scalar fields --
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return ToolResult::Error("Missing or empty 'name'".into()),
    };
    let poll_command = match args.get("poll_command").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => p,
        _ => return ToolResult::Error("Missing or empty 'poll_command'".into()),
    };
    let on_fire_message = match args.get("on_fire_message").and_then(|v| v.as_str()) {
        Some(m) if !m.is_empty() => m,
        _ => return ToolResult::Error("Missing or empty 'on_fire_message'".into()),
    };
    let interval_seconds = match args.get("interval_seconds").and_then(|v| v.as_i64()) {
        Some(i) if (0..=u32::MAX as i64).contains(&i) => i as u32,
        Some(i) => {
            return ToolResult::Error(format!(
                "interval_seconds must fit in u32 (0..={}); got {}",
                u32::MAX,
                i
            ))
        }
        None => return ToolResult::Error("Missing 'interval_seconds'".into()),
    };
    let timeout_seconds = match args.get("timeout_seconds").and_then(|v| v.as_i64()) {
        Some(i) if (1..=MAX_TIMEOUT_SECONDS as i64).contains(&i) => i as u32,
        Some(i) => {
            return ToolResult::Error(format!(
                "timeout_seconds must be in [1, {}]; got {}",
                MAX_TIMEOUT_SECONDS, i
            ))
        }
        None => 60,
    };
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // -- Per-agent name uniqueness check --
    match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(existing) => {
            for e in &existing {
                if e.kind == "watcher" && e.title == name {
                    return ToolResult::Error(format!(
                        "You already have a watcher named '{}'. Pick a different name or \
                         delete the existing one with delete_watcher first.",
                        name
                    ));
                }
            }
        }
        Err(e) => return ToolResult::Error(format!("DB error checking name collision: {}", e)),
    }

    // -- Credential arrays: parse + validate (no state mutation yet) --
    let collect_entries = match parse_collect_array(args.get("env_credentials_to_collect")) {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(e),
    };
    let reuse_entries = match parse_reuse_array(args.get("env_credentials_to_reuse"), ctx).await {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(e),
    };

    if collect_entries.len() + reuse_entries.len() > MAX_ENV_CREDENTIALS {
        return ToolResult::Error(format!(
            "env_credentials total ({} collect + {} reuse) exceeds cap of {}",
            collect_entries.len(),
            reuse_entries.len(),
            MAX_ENV_CREDENTIALS
        ));
    }

    // No duplicate env var names across the two arrays — would clobber
    // each other in the spawn env at poll time.
    let mut seen: HashSet<&str> = HashSet::new();
    for c in &collect_entries {
        if !seen.insert(c.name.as_str()) {
            return ToolResult::Error(format!(
                "Duplicate env var name '{}' across env_credentials arrays",
                c.name
            ));
        }
    }
    for r in &reuse_entries {
        if !seen.insert(r.name.as_str()) {
            return ToolResult::Error(format!(
                "Duplicate env var name '{}' across env_credentials arrays",
                r.name
            ));
        }
    }

    // -- Build the WatcherConfig. credential_refs starts populated with
    // reuse entries; collect entries get appended as their callbacks
    // resolve in handle_callback_response. --
    let credential_refs: Vec<CredentialRef> = reuse_entries
        .iter()
        .map(|r| CredentialRef {
            name: r.name.clone(),
            source_credential_id: r.source_credential_id.clone(),
            source_credential_name: r.source_credential_name.clone(),
        })
        .collect();
    let cfg = WatcherConfig {
        poll_command: poll_command.to_string(),
        interval_seconds,
        on_fire_message: on_fire_message.to_string(),
        timeout_seconds,
        description,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs,
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let config_str = match serde_json::to_string(&cfg) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    let integration = match db::create_integration(
        ctx.pool,
        "watcher",
        "watcher",
        name,
        &config_str,
        true,
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create watcher: {}", e)),
    };

    if let Err(e) = db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id).await {
        return ToolResult::Error(format!(
            "Watcher row created but failed to attach to agent: {}",
            e
        ));
    }

    // Seed `next_fire_at = now()` ONLY if we won't be waiting on
    // ask_user callbacks. With pending collects, the runtime must not
    // start polling — credentials don't exist yet, every poll would
    // fail. The last fulfilled callback in handle_callback_response
    // seeds next_fire_at then.
    let now_secs = chrono::Utc::now().timestamp();
    let pending_collects = collect_entries.len();
    if pending_collects == 0 {
        if let Err(e) = db::set_integration_next_fire_at(ctx.pool, &integration.id, now_secs).await
        {
            return ToolResult::Error(format!(
                "Watcher row created but failed to seed next_fire_at: {}",
                e
            ));
        }
    }

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "watcher".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    // -- Spawn ask_user callbacks for each collect entry. --
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };
    let mut callback_ids: Vec<String> = Vec::with_capacity(collect_entries.len());
    for entry in &collect_entries {
        // Verb phrase differs from install_common_integration's "is
        // installing ... (catalog)"; pre-format the intro here so the
        // shared helper can stay wording-agnostic.
        let intro = format!(
            "Agent '{}' wants to register watcher '{}'.",
            agent_title, name
        );
        let cb_id = match spawn_watcher_credential_callback(
            ctx,
            &integration.id,
            &agent_title,
            &intro,
            &entry.name,
            &entry.prompt,
            entry.where_to_get.as_deref(),
        )
        .await
        {
            Ok(id) => id,
            Err(e) => {
                return ToolResult::Error(format!(
                    "Watcher persisted but failed to create credential callback for {}: {}",
                    entry.name, e
                ))
            }
        };
        callback_ids.push(cb_id);
    }

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        interval_seconds,
        pending_collects,
        reused = reuse_entries.len(),
        "create_watcher: registered"
    );

    let mode_note = if interval_seconds == 0 {
        "continuous mode — reissues immediately after each exit"
    } else {
        "interval mode"
    };
    let cred_note = if pending_collects > 0 {
        format!(
            " Awaiting {} ask_user credential answer(s); polling starts once all are \
             provided. End your turn now.",
            pending_collects
        )
    } else if !reuse_entries.is_empty() {
        format!(
            " {} credential(s) reused from existing integration(s).",
            reuse_entries.len()
        )
    } else {
        String::new()
    };

    ToolResult::Success(json!({
        "status": if pending_collects > 0 { "pending_credentials" } else { "registered" },
        "integration_id": integration.id,
        "pending_credential_callback_ids": callback_ids,
        "next_fire_at": if pending_collects == 0 { Some(now_secs) } else { None },
        "note": format!(
            "Watcher '{}' registered ({}).{}",
            name, mode_note, cred_note
        ),
    }))
}

/// Spawn one `watcher_credential` ask_user callback for a watcher
/// integration's env-var collection. Both `create_watcher::exec` and
/// `install_common_integration::install_watcher_half` build the same
/// question shape (encrypted-at-rest claim, backticked env var, etc.) —
/// this fn is the single source of truth so wording can't drift.
///
/// Question text encodes the env var name in backticks so
/// `handle_callback_response` can recover it via `extract_mcp_env_var_name`
/// (kind-agnostic helper despite the name).
///
/// `intro` is pre-formatted by the caller because the leading verb phrase
/// differs ("wants to register watcher" vs "is installing watcher
/// (catalog)") and existing tests / agent-facing copy depend on the exact
/// wording at each call site.
pub(crate) async fn spawn_watcher_credential_callback(
    ctx: &ToolContext<'_>,
    integration_id: &str,
    agent_title: &str,
    intro: &str,
    cred_name: &str,
    cred_prompt: &str,
    cred_where_to_get: Option<&str>,
) -> Result<String, String> {
    let where_part = cred_where_to_get
        .map(|w| format!(" (find this at: {})", w))
        .unwrap_or_default();
    let question = format!(
        "{} Provide the value for environment variable `{}`{}. {} \
         \n\nThis credential will be encrypted at rest and substituted into the \
         watcher's spawn env at poll time. The agent never sees plaintext.",
        intro, cred_name, where_part, cred_prompt
    );
    let cb = db::create_callback(
        ctx.pool,
        &db::MessageSender::Agent(ctx.agent_id.to_string()),
        None,
        3600,
        None,
        Some(&question),
        None,
        None,
        Some(db::CredentialPurpose::Watcher.as_str()),
        Some(integration_id),
    )
    .await
    .map_err(|e| e.to_string())?;
    // Event-emit order is callback-created then ask-user; both call sites
    // historically emit in this order so the UI sees the callback row
    // before the ask_user prompt resolves.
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
            agent_title: agent_title.to_string(),
            callback_id: cb.id.clone(),
            question,
            options: vec![],
            sub_questions: Vec::new(),
            target_user: None,
            purpose: Some(db::CredentialPurpose::Watcher.as_str().to_string()),
        },
    );
    Ok(cb.id)
}

fn parse_collect_array(value: Option<&Value>) -> Result<Vec<CollectEntry>, String> {
    let Some(arr) = value else {
        return Ok(Vec::new());
    };
    let arr = arr
        .as_array()
        .ok_or_else(|| "env_credentials_to_collect must be an array".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, entry) in arr.iter().enumerate() {
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("env_credentials_to_collect[{}].name missing or empty", idx))?
            .to_string();
        validate_env_var_name(&name)
            .map_err(|e| format!("env_credentials_to_collect[{}].name: {}", idx, e))?;
        let prompt = entry
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "env_credentials_to_collect[{}].prompt missing or empty",
                    idx
                )
            })?
            .to_string();
        let where_to_get = entry
            .get("where_to_get")
            .and_then(|v| v.as_str())
            .map(String::from);
        out.push(CollectEntry {
            name,
            prompt,
            where_to_get,
        });
    }
    Ok(out)
}

async fn parse_reuse_array(
    value: Option<&Value>,
    ctx: &ToolContext<'_>,
) -> Result<Vec<ReuseEntry>, String> {
    let Some(arr) = value else {
        return Ok(Vec::new());
    };
    let arr = arr
        .as_array()
        .ok_or_else(|| "env_credentials_to_reuse must be an array".to_string())?;
    if arr.is_empty() {
        return Ok(Vec::new());
    }

    // Pre-fetch attached integrations for the security check (must be
    // attached to the caller). Single DB query for the whole array.
    let attached = db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
        .await
        .map_err(|e| format!("DB error resolving attached integrations: {}", e))?;

    let mut out = Vec::with_capacity(arr.len());
    for (idx, entry) in arr.iter().enumerate() {
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("env_credentials_to_reuse[{}].name missing or empty", idx))?
            .to_string();
        validate_env_var_name(&name)
            .map_err(|e| format!("env_credentials_to_reuse[{}].name: {}", idx, e))?;
        let from_integration_id = entry
            .get("from_integration_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "env_credentials_to_reuse[{}].from_integration_id missing or empty",
                    idx
                )
            })?;
        // Optional for HTTP sources (a single credential); required for
        // MCP/watcher sources to pick which env-var credential to reuse.
        let from_env_var = entry
            .get("from_env_var")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        // Security: source must be attached to the caller. This is the
        // boundary that prevents an agent from referencing credentials
        // on integrations they don't own.
        let source = attached
            .iter()
            .find(|i| i.id == from_integration_id)
            .ok_or_else(|| {
                format!(
                "env_credentials_to_reuse[{}]: from_integration_id '{}' is not attached to you. \
                 Use search_integrations + attach_integration first.",
                idx, from_integration_id
            )
            })?;

        // Resolve the source credential to a stable id (+ name fallback).
        // Reuse spans integration kinds so a recreated watcher can re-bind
        // the SAME credential its companion uses, instead of collecting a
        // fresh one and splitting inbound/outbound onto different tokens.
        let (source_credential_id, source_credential_name) =
            resolve_reuse_source(ctx.pool, idx, source, from_env_var).await?;

        out.push(ReuseEntry {
            name,
            source_credential_id,
            source_credential_name,
        });
    }
    Ok(out)
}

/// Resolve the credential to reuse from `source` into `(id, name)`, supporting
/// every kind that can own a credential. The id is the stable link the watcher
/// stores; the name is kept as the resolution fallback.
/// - mcp: `mcp:<id>:<from_env_var>` (from_env_var required).
/// - http: the integration's single credential — its `credential_id` FK, else
///   its `credential_lookup_name`; `from_env_var` is ignored.
/// - watcher: the `credential_refs` entry whose env-var `name` == `from_env_var`.
pub async fn resolve_reuse_source(
    pool: &sqlx::SqlitePool,
    idx: usize,
    source: &db::Integration,
    from_env_var: Option<&str>,
) -> Result<(Option<String>, String), String> {
    match source.kind.as_str() {
        "mcp" => {
            let var = from_env_var.ok_or_else(|| {
                format!(
                    "env_credentials_to_reuse[{}].from_env_var is required for an MCP source.",
                    idx
                )
            })?;
            let name = format!("mcp:{}:{}", source.id, var);
            let id = db::get_credential_id_by_name(pool, &name)
                .await
                .map_err(|e| format!("DB error verifying credential: {}", e))?;
            if id.is_none() {
                return Err(format!(
                    "env_credentials_to_reuse[{}]: credential '{}' does not exist on integration \
                     '{}'. Was it ever collected? Re-check the env var name.",
                    idx, var, source.id
                ));
            }
            Ok((id, name))
        }
        "http" => {
            // Single credential: prefer the FK, fall back to lookup_name.
            if let Some(cid) = source.credential_id.as_deref() {
                match db::get_credential(pool, cid).await {
                    Ok(Some(c)) => return Ok((Some(c.id), c.name)),
                    Ok(None) => {}
                    Err(e) => return Err(format!("DB error verifying credential: {}", e)),
                }
            }
            match source
                .config
                .get("credential_lookup_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                Some(name) => match db::get_credential_id_by_name(pool, name).await {
                    Ok(Some(id)) => Ok((Some(id), name.to_string())),
                    Ok(None) => Err(format!(
                        "env_credentials_to_reuse[{}]: source HTTP integration '{}' references \
                         credential '{}', which doesn't exist yet (not collected?).",
                        idx, source.id, name
                    )),
                    Err(e) => Err(format!("DB error verifying credential: {}", e)),
                },
                None => Err(format!(
                    "env_credentials_to_reuse[{}]: source HTTP integration '{}' has no credential \
                     to reuse.",
                    idx, source.id
                )),
            }
        }
        "watcher" => {
            let var = from_env_var.ok_or_else(|| {
                format!(
                    "env_credentials_to_reuse[{}].from_env_var is required for a watcher source.",
                    idx
                )
            })?;
            let r = source
                .config
                .get("credential_refs")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|r| r.get("name").and_then(|v| v.as_str()) == Some(var))
                })
                .ok_or_else(|| {
                    format!(
                        "env_credentials_to_reuse[{}]: source watcher '{}' has no credential env \
                         var '{}'.",
                        idx, source.id, var
                    )
                })?;
            let name = r
                .get("source_credential_name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let id = match r.get("source_credential_id").and_then(|v| v.as_str()) {
                Some(i) => Some(i.to_string()),
                None => db::get_credential_id_by_name(pool, &name)
                    .await
                    .map_err(|e| format!("DB error verifying credential: {}", e))?,
            };
            let exists = id.is_some()
                || db::get_encrypted_credential_by_name(pool, &name)
                    .await
                    .map_err(|e| format!("DB error verifying credential: {}", e))?
                    .is_some();
            if !exists {
                return Err(format!(
                    "env_credentials_to_reuse[{}]: source watcher '{}' env var '{}' points at a \
                     credential that no longer exists.",
                    idx, source.id, var
                ));
            }
            Ok((id, name))
        }
        other => Err(format!(
            "env_credentials_to_reuse[{}]: source integration '{}' is kind '{}', which has no \
             reusable credentials.",
            idx, source.id, other
        )),
    }
}

/// Env var name must be POSIX-portable (alphanumeric + underscores,
/// starting with a non-digit). Tightens the schema beyond JSON Schema's
/// minimal `string` so a bad name doesn't surface as a confusing shell
/// error inside `poll_command`.
fn validate_env_var_name(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Err("must not be empty");
    }
    if s.len() > 64 {
        return Err("must be 64 characters or fewer");
    }
    let first = s.chars().next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err("must start with a letter or underscore");
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("must contain only ASCII alphanumeric characters and underscores");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_env_var_names() {
        assert!(validate_env_var_name("TG_TOKEN").is_ok());
        assert!(validate_env_var_name("_X").is_ok());
        assert!(validate_env_var_name("FOO123").is_ok());
        assert!(validate_env_var_name("").is_err());
        assert!(validate_env_var_name("1FOO").is_err()); // starts with digit
        assert!(validate_env_var_name("foo-bar").is_err()); // hyphen
        assert!(validate_env_var_name("FOO BAR").is_err()); // space
        assert!(validate_env_var_name(&"X".repeat(65)).is_err()); // too long
    }
}
