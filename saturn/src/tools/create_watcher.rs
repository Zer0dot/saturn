//! `create_watcher` agent tool: shell-command polling that wakes the agent
//! on non-empty stdout. Row is `kind = 'watcher'`, self_only, polled by
//! `WatcherRuntime::tick` via `run_oneshot`.
//! Credentials (combinable): `env_credentials_to_collect` (ask_user, then
//! encrypted) or `env_credentials_to_reuse` (decrypted at poll time). Agent
//! never sees plaintext — any leak path exposes it in the LLM trace.

use super::{
    integration_auth::{create_attached_integration, request_integration_credential},
    Args, ToolContext, ToolOut,
};
use crate::api::integrations::{CredentialRef, WatcherConfig};
use crate::db;
use crate::events::IntegrationActor;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::HashSet;
use tracing::info;

pub(crate) const MAX_TIMEOUT_SECONDS: u32 = 600;

/// Cap on env_credentials so one call can't queue mass ask_user prompts.
const MAX_ENV_CREDENTIALS: usize = 16;

pub fn tool() -> Tool {
    Tool::new("create_watcher")
        .with_description(
            "Register a sandboxed `poll_command`: exit 0 + non-empty stdout fires; \
             empty stdout = no fire = no LLM cost. Fires default to ephemeral one-turn \
             forks (history untouched). `persistent: true` delivers to your inbox; \
             `priority: true` requires `persistent: true` and interrupts your active turn. \
             \
             Continuous mode (`interval_seconds = 0`) reissues after exit; use long-poll \
             APIs for low-latency alerts. \
             \
             Credentials (optional, combinable; encrypted, never pasted in chat): \
             - `env_credentials_to_collect: [{name, prompt, where_to_get?}]`: ask_user once per credential. \
             - `env_credentials_to_reuse: [{name, from_integration_id, from_env_var?}]`: reuse from an \
               attached MCP/HTTP/watcher. Reference injected env vars in `poll_command`."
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
                "persistent": {
                    "type": "boolean",
                    "description": "Default false: fires spawn an ephemeral fork (history untouched). true: fires land in your inbox."
                },
                "priority": {
                    "type": "boolean",
                    "description": "Default false. true interrupts the recipient and queues ahead of ordinary messages; requires persistent: true."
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

/// One entry in `env_credentials_to_collect`.
struct CollectEntry {
    name: String,
    prompt: String,
    where_to_get: Option<String>,
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let name = args.nonempty_str("name")?;
    let poll_command = args.nonempty_str("poll_command")?;
    let on_fire_message = args.nonempty_str("on_fire_message")?;
    let interval_seconds = match args.opt_i64("interval_seconds") {
        Some(i) if (0..=u32::MAX as i64).contains(&i) => i as u32,
        Some(i) => {
            return Err(format!(
                "interval_seconds must fit in u32 (0..={}); got {}",
                u32::MAX,
                i
            )
            .into())
        }
        None => return Err("Missing 'interval_seconds'".into()),
    };
    let timeout_seconds = match args.opt_i64("timeout_seconds") {
        Some(i) if (1..=MAX_TIMEOUT_SECONDS as i64).contains(&i) => i as u32,
        Some(i) => {
            return Err(format!(
                "timeout_seconds must be in [1, {}]; got {}",
                MAX_TIMEOUT_SECONDS, i
            )
            .into())
        }
        None => 60,
    };
    let persistent = args.bool_or("persistent", false);
    let priority = match args.get("priority") {
        None => false,
        Some(Value::Bool(priority)) => *priority,
        _ => return Err("'priority' must be a boolean".into()),
    };
    if priority && !persistent {
        return Err("priority: true requires persistent: true".into());
    }

    let existing = db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
        .await
        .map_err(|e| format!("DB error checking name collision: {}", e))?;
    if existing
        .iter()
        .any(|e| e.kind == "watcher" && e.title == name)
    {
        return Err(format!(
            "You already have a watcher named '{}'. Pick a different name or \
             delete the existing one with delete_watcher first.",
            name
        )
        .into());
    }

    // Parse + validate credential arrays before any state mutation.
    let collect_entries = parse_collect_array(args.get("env_credentials_to_collect"))?;
    let reuse = args.get("env_credentials_to_reuse");
    let credential_refs = parse_reuse_array(reuse, ctx.pool, &existing).await?;
    let reused = credential_refs.len();
    if collect_entries.len() + reused > MAX_ENV_CREDENTIALS {
        return Err(format!(
            "env_credentials total ({} collect + {} reuse) exceeds cap of {}",
            collect_entries.len(),
            reused,
            MAX_ENV_CREDENTIALS
        )
        .into());
    }

    // Duplicate env var names across the arrays would clobber in the spawn env.
    let mut seen: HashSet<&str> = HashSet::new();
    let collect_names = collect_entries.iter().map(|c| c.name.as_str());
    for env_name in collect_names.chain(credential_refs.iter().map(|r| r.name.as_str())) {
        if !seen.insert(env_name) {
            return Err(format!(
                "Duplicate env var name '{}' across env_credentials arrays",
                env_name
            )
            .into());
        }
    }

    // Reuse entries seed credential_refs; collects append on callback resolve.
    let cfg = WatcherConfig {
        poll_command: poll_command.to_string(),
        interval_seconds,
        on_fire_message: on_fire_message.to_string(),
        timeout_seconds,
        description: args.opt_str("description").map(String::from),
        persistent,
        priority,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs,
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let mut config =
        serde_json::to_value(&cfg).map_err(|e| format!("Failed to serialize config: {}", e))?;

    let pending_collects = collect_entries.len();
    if pending_collects > 0 {
        config["credential_collection_count"] = json!(pending_collects);
    }
    let config_str = config.to_string();
    // Seed next_fire_at only with no pending collects — polling before the
    // credentials exist would fail; the last fulfilled callback seeds it.
    let now_secs = chrono::Utc::now().timestamp();
    let next_fire_at = (pending_collects == 0).then_some(now_secs);
    let integration = create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration {
            next_fire_at,
            ..db::NewAttachedIntegration::by_agent("watcher", name, &config_str, ctx.agent_id)
        },
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    .map_err(|e| format!("Failed to create watcher: {}", e))?;

    let agent_title = ctx.agent_title().await;
    let intro = format!(
        "Agent '{}' wants to register watcher '{}'.",
        agent_title, name
    );
    let mut callback_ids: Vec<String> = Vec::with_capacity(pending_collects);
    for entry in &collect_entries {
        let cb_id = spawn_watcher_credential_callback(
            ctx,
            &integration.id,
            &agent_title,
            &intro,
            &entry.name,
            &entry.prompt,
            entry.where_to_get.as_deref(),
        )
        .await
        .map_err(|e| {
            format!(
                "Watcher persisted but failed to create credential callback for {}: {}",
                entry.name, e
            )
        })?;
        callback_ids.push(cb_id);
    }

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        interval_seconds,
        pending_collects,
        reused,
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
    } else if reused > 0 {
        format!(
            " {} credential(s) reused from existing integration(s).",
            reused
        )
    } else {
        String::new()
    };

    Ok(json!({
        "status": if pending_collects > 0 { "pending_credentials" } else { "registered" },
        "integration_id": integration.id,
        "pending_credential_callback_ids": callback_ids,
        "next_fire_at": next_fire_at,
        "note": format!(
            "Watcher '{}' registered ({}).{}",
            name, mode_note, cred_note
        ),
    }))
}

/// Single source of the `watcher_credential` question wording (shared with
/// `install_common_integration`); backticks the env var name so
/// `handle_callback_response` can recover it via `extract_mcp_env_var_name`.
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
        "Provide the value for `{}`. {}{} {} \
         \n\nThis credential will be encrypted at rest and used by the watcher at poll time.",
        cred_name, intro, where_part, cred_prompt
    );
    request_integration_credential(
        ctx.pool,
        ctx.events,
        ctx.agent_id,
        agent_title,
        integration_id,
        db::CredentialPurpose::Watcher,
        question,
    )
    .await
    .map_err(|e| e.to_string())
}

/// The entries of array argument `key`; absent means none.
fn entries<'a>(value: Option<&'a Value>, key: &str) -> Result<&'a [Value], String> {
    match value {
        None => Ok(&[]),
        Some(value) => value
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| format!("{key} must be an array")),
    }
}

fn entry_str<'a>(entry: &'a Value, key: &str, idx: usize, field: &str) -> Result<&'a str, String> {
    entry
        .opt_str(field)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key}[{idx}].{field} missing or empty"))
}

fn entry_env_name(entry: &Value, key: &str, idx: usize) -> Result<String, String> {
    let name = entry_str(entry, key, idx, "name")?;
    validate_env_var_name(name).map_err(|e| format!("{key}[{idx}].name: {e}"))?;
    Ok(name.to_string())
}

fn parse_collect_array(value: Option<&Value>) -> Result<Vec<CollectEntry>, String> {
    const KEY: &str = "env_credentials_to_collect";
    let mut out = Vec::new();
    for (idx, entry) in entries(value, KEY)?.iter().enumerate() {
        out.push(CollectEntry {
            name: entry_env_name(entry, KEY, idx)?,
            prompt: entry_str(entry, KEY, idx, "prompt")?.to_string(),
            where_to_get: entry.opt_str("where_to_get").map(String::from),
        });
    }
    Ok(out)
}

/// `attached` is the caller's integrations: a reuse source must be one of them.
async fn parse_reuse_array(
    value: Option<&Value>,
    pool: &sqlx::SqlitePool,
    attached: &[db::Integration],
) -> Result<Vec<CredentialRef>, String> {
    const KEY: &str = "env_credentials_to_reuse";
    let arr = entries(value, KEY)?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, entry) in arr.iter().enumerate() {
        let name = entry_env_name(entry, KEY, idx)?;
        let from_integration_id = entry_str(entry, KEY, idx, "from_integration_id")?;
        // Optional for HTTP sources; required for MCP/watcher to pick the var.
        let from_env_var = entry.opt_str("from_env_var").filter(|s| !s.is_empty());

        // Security: source integration must be attached to caller, not just exist.
        let source = attached
            .iter()
            .find(|i| i.id == from_integration_id)
            .ok_or_else(|| {
                format!(
                    "{KEY}[{idx}]: from_integration_id '{from_integration_id}' is not attached \
                     to you. Use search_integrations + attach_integration first."
                )
            })?;

        // Resolves (id, name) so a recreated watcher rebinds the same credential.
        let (source_credential_id, source_credential_name) =
            resolve_reuse_source(pool, idx, source, from_env_var).await?;
        out.push(CredentialRef {
            name,
            source_credential_id,
            source_credential_name,
        });
    }
    Ok(out)
}

/// Resolves the credential to reuse into `(id, name)` (id stored, name is fallback).
/// mcp: `mcp:<id>:<var>` (var required). http: its single credential (`credential_id`
/// FK else `credential_lookup_name`; var ignored). watcher: `credential_refs` entry == var.
pub async fn resolve_reuse_source(
    pool: &sqlx::SqlitePool,
    idx: usize,
    source: &db::Integration,
    from_env_var: Option<&str>,
) -> Result<(Option<String>, String), String> {
    if super::mcp_catalog::Chat::installed(&source.config).is_some() {
        return Err("Channel-bound bot tokens cannot be reused by shell watchers".into());
    }
    let at = format!("env_credentials_to_reuse[{idx}]");
    match source.kind.as_str() {
        "mcp" => {
            let var = from_env_var
                .ok_or_else(|| format!("{at}.from_env_var is required for an MCP source."))?;
            let name = format!("mcp:{}:{}", source.id, var);
            let id = db::get_credential_id_by_name(pool, &name)
                .await
                .map_err(|e| format!("DB error verifying credential: {}", e))?;
            if id.is_none() {
                return Err(format!(
                    "{at}: credential '{}' does not exist on integration \
                     '{}'. Was it ever collected? Re-check the env var name.",
                    var, source.id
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
                .opt_str("credential_lookup_name")
                .filter(|s| !s.is_empty())
            {
                Some(name) => match db::get_credential_id_by_name(pool, name).await {
                    Ok(Some(id)) => Ok((Some(id), name.to_string())),
                    Ok(None) => Err(format!(
                        "{at}: source HTTP integration '{}' references \
                         credential '{}', which doesn't exist yet (not collected?).",
                        source.id, name
                    )),
                    Err(e) => Err(format!("DB error verifying credential: {}", e)),
                },
                None => Err(format!(
                    "{at}: source HTTP integration '{}' has no credential \
                     to reuse.",
                    source.id
                )),
            }
        }
        "watcher" => {
            let var = from_env_var
                .ok_or_else(|| format!("{at}.from_env_var is required for a watcher source."))?;
            let r = source
                .config
                .get("credential_refs")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.iter().find(|r| r.opt_str("name") == Some(var)))
                .ok_or_else(|| {
                    format!(
                        "{at}: source watcher '{}' has no credential env \
                         var '{}'.",
                        source.id, var
                    )
                })?;
            let name = r
                .opt_str("source_credential_name")
                .unwrap_or_default()
                .to_string();
            let id = match r.opt_str("source_credential_id") {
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
                    "{at}: source watcher '{}' env var '{}' points at a \
                     credential that no longer exists.",
                    source.id, var
                ));
            }
            Ok((id, name))
        }
        other => Err(format!(
            "{at}: source integration '{}' is kind '{}', which has no \
             reusable credentials.",
            source.id, other
        )),
    }
}

/// Env var names must be POSIX-portable: `[A-Za-z_][A-Za-z0-9_]*`, ≤64 chars.
pub(crate) fn validate_env_var_name(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Err("must not be empty");
    }
    if matches!(s, "HOME" | "PATH") {
        return Err("is reserved for Saturn's target shell environment");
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
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    fn watcher(name: &str, credentials: Value) -> Value {
        let mut args = json!({
            "name": name, "poll_command": "true", "on_fire_message": "fired",
            "interval_seconds": 60,
        });
        let args_map = args.as_object_mut().unwrap();
        args_map.extend(credentials.as_object().unwrap().clone());
        args
    }

    #[tokio::test]
    async fn only_an_attached_integrations_credential_can_be_reused() {
        let pool = pool().await;
        let (owner, caller) = (agent(&pool, "Owner").await, agent(&pool, "Caller").await);
        let rig = Rig::new(&pool);
        let user = db::create_user(&pool, "Alice").await.unwrap();
        let credential = db::create_credential(&pool, &user.id, "api-key", vec![1])
            .await
            .unwrap();
        let config = json!({"credential_lookup_name": "api-key"}).to_string();
        let source = db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent("http", "API", &config, &owner.id),
        )
        .await
        .unwrap();
        // The caller's own integration must not stand in for the named one.
        db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent("http", "Own", &config, &caller.id),
        )
        .await
        .unwrap();
        let args = watcher(
            "w",
            json!({"env_credentials_to_reuse": [
                {"name": "TOKEN", "from_integration_id": source.id}
            ]}),
        );

        let refused = rig.run(&caller.id, "create_watcher", &args).await;
        assert_eq!(
            refused.unwrap_err().0,
            format!(
                "env_credentials_to_reuse[0]: from_integration_id '{}' is not attached to you. \
                 Use search_integrations + attach_integration first.",
                source.id
            )
        );
        let rows = db::get_integrations_for_agent(&pool, &caller.id).await;
        assert_eq!(rows.unwrap().len(), 1, "no watcher row");

        db::create_agent_integration(&pool, &caller.id, &source.id)
            .await
            .unwrap();
        let created = rig.run(&caller.id, "create_watcher", &args).await.unwrap();
        assert_eq!(created["status"], "registered");
        let id = created["integration_id"].as_str().unwrap();
        let row = db::get_integration(&pool, id).await.unwrap().unwrap();
        assert_eq!(
            row.config["credential_refs"],
            json!([{
                "name": "TOKEN",
                "source_credential_id": credential.id,
                "source_credential_name": "api-key",
            }])
        );
    }

    #[tokio::test]
    async fn malformed_credential_entries_are_refused_before_any_write() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let rig = Rig::new(&pool);
        let collect = |entries: Value| json!({"env_credentials_to_collect": entries});
        let reuse = |entries: Value| json!({"env_credentials_to_reuse": entries});
        let many: Vec<Value> = (0..=MAX_ENV_CREDENTIALS)
            .map(|i| json!({"name": format!("V{i}"), "prompt": "p"}))
            .collect();
        for (credentials, expected) in [
            (
                collect(json!("TOKEN")),
                "env_credentials_to_collect must be an array",
            ),
            (
                collect(json!([{"prompt": "p"}])),
                "env_credentials_to_collect[0].name missing or empty",
            ),
            (
                collect(json!([{"name": "A", "prompt": "p"}, {"name": "B", "prompt": ""}])),
                "env_credentials_to_collect[1].prompt missing or empty",
            ),
            (
                collect(json!([{"name": "PATH", "prompt": "p"}])),
                "env_credentials_to_collect[0].name: is reserved for Saturn's target shell \
                 environment",
            ),
            (
                reuse(json!({})),
                "env_credentials_to_reuse must be an array",
            ),
            (
                reuse(json!([{"name": "", "from_integration_id": "i"}])),
                "env_credentials_to_reuse[0].name missing or empty",
            ),
            (
                reuse(json!([{"name": "A"}])),
                "env_credentials_to_reuse[0].from_integration_id missing or empty",
            ),
            (
                collect(json!([{"name": "A", "prompt": "p"}, {"name": "A", "prompt": "q"}])),
                "Duplicate env var name 'A' across env_credentials arrays",
            ),
            (
                collect(json!(many)),
                "env_credentials total (17 collect + 0 reuse) exceeds cap of 16",
            ),
        ] {
            let refused = rig
                .run(&caller.id, "create_watcher", &watcher("w", credentials))
                .await;
            assert_eq!(refused.unwrap_err().0, expected);
        }
        let rows = db::get_integrations_for_agent(&pool, &caller.id).await;
        assert!(rows.unwrap().is_empty());
    }

    #[test]
    fn schema_offers_the_persistent_key() {
        let schema = tool().schema.expect("create_watcher schema");
        assert!(schema["properties"]["persistent"].is_object());
    }

    #[test]
    fn validates_env_var_names() {
        assert!(validate_env_var_name("TG_TOKEN").is_ok());
        assert!(validate_env_var_name("_X").is_ok());
        assert!(validate_env_var_name("FOO123").is_ok());
        assert!(validate_env_var_name("").is_err());
        for name in ["HOME", "PATH"] {
            let error = validate_env_var_name(name).expect_err("target env is reserved");
            assert!(error.contains("reserved"));
        }
        assert!(validate_env_var_name("1FOO").is_err()); // starts with digit
        assert!(validate_env_var_name("foo-bar").is_err()); // hyphen
        assert!(validate_env_var_name("FOO BAR").is_err()); // space
        assert!(validate_env_var_name(&"X".repeat(65)).is_err()); // too long
    }
}
