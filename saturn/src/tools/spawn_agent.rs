//! spawn_agent tool - create new agents.

use super::{ToolContext, ToolResult};
use crate::db::{self, Callback, Message, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tracing::debug;

/// Agent-facing spawn-cap refusal: unlike `AgentCapError`'s user-facing
/// Display, points at paths an agent can take (it has no terminate tool).
pub(super) fn agent_cap_message(current: usize, max: usize) -> String {
    format!(
        "Agent cap reached: {current}/{max} persistent agents. You can't terminate agents to make \
         room (only the user can). Instead: do the task yourself, delegate to an existing agent, or \
         use an ephemeral `ask_agent` fork (doesn't count against the cap). Ask the user to free a \
         slot or raise the cap only if the work needs a new persistent agent."
    )
}

/// Resolves (request_callback, auto_terminate_after_callback); forces both
/// true for ephemeral callers so the child cascade-terminates with it,
/// otherwise passes the requested values through unchanged.
pub(super) fn resolve_cascade_flags(
    is_ephemeral: bool,
    requested_callback: bool,
    requested_auto_terminate: bool,
) -> (bool, bool) {
    if is_ephemeral {
        (true, true)
    } else {
        (requested_callback, requested_auto_terminate)
    }
}

/// Trims and drops blank → `None`; shared by the raw-arg and post-expansion
/// paths so a blank field never stores an empty addendum.
pub(super) fn normalize_prompt(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// Normalizes the optional `system_prompt` arg before include expansion.
pub(super) fn parse_system_prompt(args: &Value) -> Option<&str> {
    normalize_prompt(args.get("system_prompt").and_then(|v| v.as_str()))
}

/// Cap on the expanded system prompt; keeps includes from bloating every turn.
/// Only enforced once an include actually expands, so plain prompts stay uncapped.
const MAX_EXPANDED_PROMPT_BYTES: usize = 64 * 1024;

/// Expands `{{$SHARED/<file>}}` / `{{$WS/<file>}}` markers by inlining file
/// contents once at spawn (snapshot); any other `{{...}}` passes verbatim.
pub(super) fn expand_prompt_includes(
    prompt: &str,
    workspace_dir: Option<&std::path::Path>,
    shared_dir: Option<&std::path::Path>,
) -> Result<String, String> {
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    let mut expanded_any = false;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // Unclosed marker: keep the tail verbatim.
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let inner = after[..end].trim();
        // An include triggers only on an exact `$SHARED/` / `$WS/` prefix;
        // everything else (incl. `$WSDL`, `$shared/…`) passes through verbatim.
        if let Some(rel) = inner.strip_prefix("$SHARED/") {
            out.push_str(&read_include("$SHARED", shared_dir, rel)?);
            expanded_any = true;
            enforce_prompt_cap(&out)?;
        } else if let Some(rel) = inner.strip_prefix("$WS/") {
            out.push_str(&read_include("$WS", workspace_dir, rel)?);
            expanded_any = true;
            enforce_prompt_cap(&out)?;
        } else {
            out.push_str(&rest[start..start + 2 + end + 2]);
        }
        rest = &rest[start + 2 + end + 2..];
    }
    out.push_str(rest);
    // Once any include fired, the whole expansion is capped — including literal
    // text before/between/after markers that the per-include checks skip.
    if expanded_any {
        enforce_prompt_cap(&out)?;
    }
    Ok(out)
}

fn enforce_prompt_cap(out: &str) -> Result<(), String> {
    if out.len() > MAX_EXPANDED_PROMPT_BYTES {
        return Err(format!(
            "Expanded system_prompt exceeds {MAX_EXPANDED_PROMPT_BYTES} bytes. Trim the included files."
        ));
    }
    Ok(())
}

/// Real filesystem path behind an open fd; lets `read_include` re-verify
/// containment *after* open so a symlink swapped in post-canonicalize can't
/// redirect the read. Linux-primary; the macOS branch is dev-only best-effort.
#[cfg(target_os = "linux")]
fn fd_real_path(
    file: &std::fs::File,
    _fallback: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::io::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(target_os = "linux"))]
fn fd_real_path(
    _file: &std::fs::File,
    fallback: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    fallback.canonicalize()
}

/// Reads one include target with lexical + open-then-verify containment under
/// `base`, bounding the per-file read so no single file can OOM the process.
fn read_include(alias: &str, base: Option<&std::path::Path>, rel: &str) -> Result<String, String> {
    use std::io::Read;
    let Some(base) = base else {
        return Err(format!(
            "Include {alias}/{rel} unavailable: workspace isolation is disabled on this canvas"
        ));
    };
    if rel.is_empty() {
        return Err(format!("Include {alias}/ rejected: missing filename"));
    }
    let rel_path = std::path::Path::new(rel);
    let lexical_ok = rel_path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !lexical_ok {
        return Err(format!(
            "Include {alias}/{rel} rejected: path escapes {alias}"
        ));
    }
    let canon_base = base
        .canonicalize()
        .map_err(|e| format!("Include {alias}/{rel} failed: {alias} unavailable ({e})"))?;
    let target = canon_base.join(rel_path);
    let file =
        std::fs::File::open(&target).map_err(|e| format!("Include {alias}/{rel} failed: {e}"))?;
    let real =
        fd_real_path(&file, &target).map_err(|e| format!("Include {alias}/{rel} failed: {e}"))?;
    if !real.starts_with(&canon_base) {
        return Err(format!(
            "Include {alias}/{rel} rejected: path escapes {alias}"
        ));
    }
    // take() bounds the read regardless of on-disk size; check size before
    // UTF-8 so an over-cap file reports the cap, not a confusing decode error.
    let mut bytes = Vec::new();
    file.take(MAX_EXPANDED_PROMPT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Include {alias}/{rel} failed: {e}"))?;
    if bytes.len() > MAX_EXPANDED_PROMPT_BYTES {
        return Err(format!(
            "Expanded system_prompt exceeds {MAX_EXPANDED_PROMPT_BYTES} bytes. Trim the included files."
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("Include {alias}/{rel} failed: not valid UTF-8"))
}

pub fn tool() -> Tool {
    Tool::new("spawn_agent")
        .with_description("Create a child for substantial independent work or context isolation when that benefit exceeds handoff cost; do tightly coupled work yourself. Respect assignment delegation limits. Provide a concise `system_prompt` for role and standing constraints, and task/evidence in `message`. Use request_callback=true when a result is needed; retain repair collaborators rather than replacing them every round.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Name for the new agent"
                },
                "role": {
                    "type": "string",
                    "description": "Optional role (for discovery)"
                },
                "message": {
                    "type": "string",
                    "description": "Initial instructions for the agent"
                },
                "request_callback": {
                    "type": "boolean",
                    "description": "If true, child MUST respond back when done"
                },
                "expected_wait_secs": {
                    "type": "integer",
                    "description": "Estimated time in seconds for the child to respond. Used for reminder timing."
                },
                "idle_timeout_secs": {
                    "type": "integer",
                    "description": "Idle timeout in seconds before auto-termination. 0 = never auto-terminate (immortal). Omit for global default."
                },
                "auto_terminate_after_callback": {
                    "type": "boolean",
                    "description": "If true, the child terminates automatically after it fulfills the spawn callback. Use for one-shot workers (reviewer, test-runner, single research query) so they don't linger idle. Requires request_callback=true."
                },
                "model_tier": {
                    "type": "string",
                    "enum": ["cheap", "normal", "powerful"],
                    "description": "Model tier for the new agent. Omit for system default."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "Persistent custom instructions appended to the child's system prompt on every turn (after the global addendum). Use for a durable role/persona or standing constraints the child should always follow — not for one-off task details, which belong in `message`. Supports file includes: `{{$SHARED/<file>}}` and `{{$WS/<file>}}` are replaced with that file's contents once at spawn (snapshot — later edits to the file don't affect the agent). Paths resolve against YOUR (the spawning agent's) shared/private workspace, not the child's."
                }
            },
            "required": ["title", "message"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(title) = args.get("title").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'title'".into());
    };
    // Titles are the addressable identity for ask_agent/send_message: must be
    // unique across active agents and not collide with a user display_name.
    if let Err(msg) = db::validate_agent_title(title) {
        return ToolResult::Error(msg);
    }
    if let Err(msg) = db::check_agent_name_available(ctx.pool, title).await {
        return ToolResult::Error(msg);
    }
    let Some(message) = args.get("message").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'message'".into());
    };
    let role = args.get("role").and_then(|v| v.as_str());
    let expanded_prompt = match parse_system_prompt(args)
        .map(|sp| expand_prompt_includes(sp, ctx.workspace_dir, ctx.shared_dir))
        .transpose()
    {
        Ok(sp) => sp,
        Err(e) => return ToolResult::Error(e),
    };
    // Expanded-to-blank (e.g. an empty include) stores None, not an empty addendum.
    let system_prompt = normalize_prompt(expanded_prompt.as_deref());
    let request_callback = args
        .get("request_callback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let auto_terminate_after_callback = args
        .get("auto_terminate_after_callback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Ephemeral cascade: force both flags true so the child cascade-terminates
    // with its parent; must run before the validation check below.
    let (request_callback, auto_terminate_after_callback) = resolve_cascade_flags(
        ctx.ephemeral_parent_id.is_some(),
        request_callback,
        auto_terminate_after_callback,
    );
    if ctx.ephemeral_parent_id.is_some() {
        debug!(
            parent_id = %ctx.agent_id,
            "spawn_agent: ephemeral context — forcing request_callback=true + auto_terminate_after_callback=true on child"
        );
    }

    // auto_terminate is keyed off fulfilling the spawn callback; without one
    // there's nothing to fulfill, so it would silently no-op.
    if auto_terminate_after_callback && !request_callback {
        return ToolResult::Error(
            "auto_terminate_after_callback=true requires request_callback=true".into(),
        );
    }

    let sender_workstream = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) => agent.workstream,
        Ok(None) => None,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    debug!(
        parent_id = %ctx.agent_id,
        child_title = %title,
        parent_workstream = ?sender_workstream,
        "spawn_agent: inheriting workstream from parent"
    );

    let model_tier = args.get("model_tier").and_then(|v| v.as_str());
    let model = match ctx.resolved_tiers.resolve(model_tier) {
        Ok(m) => m,
        Err(e) => return ToolResult::Error(e),
    };

    let idle_timeout_secs = args.get("idle_timeout_secs").and_then(|v| v.as_i64());

    // Cap gate, same rail as POST /agents. Skipped when limits disabled or
    // caller is itself an ephemeral fork (the cap is on persistent agents).
    if ctx.limits.enabled {
        match db::check_persistent_agent_cap(ctx.pool, ctx.limits.max_persistent_agents).await {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => {
                return ToolResult::Error(format!("DB error: {}", e));
            }
            Err(db::AgentCapError::Reached { current, max }) => {
                return ToolResult::Error(agent_cap_message(current, max));
            }
        }
    }

    let agent = match db::create_agent(
        ctx.pool,
        title,
        role,
        Some(ctx.agent_id),
        idle_timeout_secs,
        system_prompt,
        Some(&model),
        // Global default reasoning effort; overridable later via config UI.
        None,
        auto_terminate_after_callback,
    )
    .await
    {
        Ok(a) => a,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    // Workspace dir chowned to bash.user (isolation enabled) for sudo-free git/npm.
    if let Some(shared_dir) = ctx.shared_dir {
        let agent_dir = shared_dir
            .parent()
            .unwrap_or(std::path::Path::new("/workspace"))
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_live_agent_dir(
            ctx.pool,
            &agent_dir,
            &agent.id,
            ctx.config.bash.user.as_deref(),
        )
        .await
        {
            tracing::warn!(
                "Failed to create workspace for spawned agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        ctx.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: Some(ctx.agent_id.to_string()),
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
            avatar_path: None,
        },
    );

    // Atomically write the callback obligation, spawn-callback pin, and the
    // child's task message — see write_spawn_task for why this must be one tx.
    let ping_interval = ctx.config.callback_ping_interval_secs;
    let expected_wait = args
        .get("expected_wait_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(ping_interval)
        .max(ping_interval);
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    let (callback, msg) = match write_spawn_task(
        ctx.pool,
        ctx.agent_id,
        &agent.id,
        message,
        sender_workstream.as_deref(),
        request_callback,
        auto_terminate_after_callback,
        expected_wait,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("Failed to write spawn task: {}", e)),
    };
    let callback_id = callback.map(|c| c.id);

    // Emit only after commit so observers never react to a row that could roll back.
    if let Some(cb_id) = &callback_id {
        events::emit(
            ctx.events,
            SystemEvent::CallbackCreated {
                id: cb_id.clone(),
                from: ctx.agent_id.to_string(),
                to: agent.id.clone(),
            },
        );
    }
    events::emit(
        ctx.events,
        SystemEvent::MessageSent {
            id: msg.id,
            sender: sender.clone(),
            to: agent.id.clone(),
            msg_type: if request_callback {
                "callback_request"
            } else {
                "standard"
            }
            .to_string(),
            urgency: "normal".to_string(),
            payload: msg.payload,
            created_at: msg.created_at,
            workstream: sender_workstream.clone(),
            attachments: vec![],
        },
    );

    let mut response = json!({
        "status": "spawned",
        "agent_id": agent.id,
        "title": agent.title
    });
    if let Some(cb_id) = callback_id {
        response["callback_id"] = json!(cb_id);
        response["note"] = json!("Child must respond with this callback_id");
    }
    ToolResult::Success(response)
}

/// Writes callback obligation, spawn-callback pin, and child task in one tx.
/// Must be atomic: obligation-before-task would let the dispatcher ping a
/// zombie obligation, or an auto-terminating child fulfill it empty and vanish.
#[allow(clippy::too_many_arguments)]
async fn write_spawn_task(
    pool: &SqlitePool,
    parent_id: &str,
    child_id: &str,
    message: &str,
    workstream: Option<&str>,
    request_callback: bool,
    auto_terminate_after_callback: bool,
    expected_wait: u64,
) -> Result<(Option<Callback>, Message), sqlx::Error> {
    let sender = MessageSender::Agent(parent_id.to_string());
    let mut tx = pool.begin().await?;

    let callback = if request_callback {
        let cb = db::create_callback(
            &mut *tx,
            &sender,
            Some(child_id),
            expected_wait,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await?;
        if auto_terminate_after_callback {
            db::set_agent_spawn_callback_id(&mut *tx, child_id, &cb.id).await?;
        }
        Some(cb)
    } else {
        None
    };

    let msg_type = if request_callback {
        MessageType::CallbackRequest
    } else {
        MessageType::Standard
    };
    let msg = db::create_message(
        &mut *tx,
        &sender,
        child_id,
        msg_type,
        db::Urgency::Normal,
        workstream,
        message,
        callback.as_ref().map(|c| c.id.as_str()),
        None,
    )
    .await?;

    tx.commit().await?;
    Ok((callback, msg))
}

#[cfg(test)]
mod tests {
    use super::{
        agent_cap_message, expand_prompt_includes, normalize_prompt, parse_system_prompt,
        resolve_cascade_flags, write_spawn_task, MAX_EXPANDED_PROMPT_BYTES,
    };
    use crate::db::{self, MessageSender, MessageType};
    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use sqlx::SqlitePool;

    async fn mem_pool() -> SqlitePool {
        let opts = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        db::ensure_system_user(&pool).await.unwrap();
        pool
    }

    /// Obligation + task commit atomically, so the child is never pingable
    /// with an empty inbox and never prematurely fulfills its spawn callback.
    #[tokio::test]
    async fn write_spawn_task_atomic_obligation_is_not_pingable() {
        let pool = mem_pool().await;
        let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let child = db::create_agent(
            &pool,
            "child",
            None,
            Some(&parent.id),
            None,
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();

        let (callback, msg) = write_spawn_task(
            &pool,
            &parent.id,
            &child.id,
            "review this PR",
            None,
            true,
            true,
            60,
        )
        .await
        .unwrap();

        let cb = callback.expect("callback created");
        assert_eq!(msg.msg_type, MessageType::CallbackRequest);
        assert_eq!(msg.callback_id.as_deref(), Some(cb.id.as_str()));
        let reread = db::get_agent(&pool, &child.id).await.unwrap().unwrap();
        assert_eq!(reread.spawn_callback_id.as_deref(), Some(cb.id.as_str()));

        // The obligation shipped with an unread task → not a ping target.
        let needing = db::list_agents_needing_callback_ping(&pool, 1)
            .await
            .unwrap();
        assert!(!needing.iter().any(|a| a.id == child.id));

        // A queued system ping must not preempt the pending task message.
        db::create_message(
            &pool,
            &MessageSender::System,
            &child.id,
            MessageType::System,
            db::Urgency::Normal,
            None,
            "SYSTEM REMINDER: unfulfilled callbacks",
            None,
            None,
        )
        .await
        .unwrap();
        let next = db::get_next_message(&pool, &child.id, None)
            .await
            .unwrap()
            .unwrap();
        // Task message wins, confirming precedence over the ping.
        assert_eq!(next.msg_type, MessageType::CallbackRequest);
        assert_eq!(next.payload, "review this PR");
    }

    /// `request_callback=false`: plain Standard task, no obligation.
    #[tokio::test]
    async fn write_spawn_task_without_callback_writes_standard() {
        let pool = mem_pool().await;
        let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let child = db::create_agent(
            &pool,
            "child",
            None,
            Some(&parent.id),
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();

        let (callback, msg) = write_spawn_task(
            &pool,
            &parent.id,
            &child.id,
            "do the thing",
            None,
            false,
            false,
            60,
        )
        .await
        .unwrap();

        assert!(callback.is_none());
        assert_eq!(msg.msg_type, MessageType::Standard);
        assert!(msg.callback_id.is_none());

        // No obligation → never pingable.
        let needing = db::list_agents_needing_callback_ping(&pool, 1)
            .await
            .unwrap();
        assert!(!needing.iter().any(|a| a.id == child.id));

        let next = db::get_next_message(&pool, &child.id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.msg_type, MessageType::Standard);
    }

    #[test]
    fn tool_description_delegates_by_benefit_not_quota() {
        let definition = super::tool();
        let description = definition.description.as_deref().unwrap();
        assert!(description.contains("substantial independent work"));
        assert!(description.contains("Respect assignment delegation limits"));
        assert!(description.contains("retain repair collaborators"));
        assert!(!description.contains("aggressively"));
        assert!(!description.contains("Most moderate-to-complex tasks should"));
    }

    #[test]
    fn parse_system_prompt_extracts_present_value() {
        let args = json!({ "system_prompt": "Always answer in haiku." });
        assert_eq!(parse_system_prompt(&args), Some("Always answer in haiku."));
    }

    #[test]
    fn parse_system_prompt_trims_and_drops_blank() {
        // Blank/absent must persist as None, never an empty addendum.
        assert_eq!(
            parse_system_prompt(&json!({ "system_prompt": "   " })),
            None
        );
        assert_eq!(parse_system_prompt(&json!({ "system_prompt": "" })), None);
        assert_eq!(parse_system_prompt(&json!({})), None);
        assert_eq!(
            parse_system_prompt(&json!({ "system_prompt": "  be terse  " })),
            Some("be terse")
        );
    }

    #[test]
    fn parse_system_prompt_ignores_non_string() {
        // Wrong-typed value is treated as absent, not a spawn error.
        assert_eq!(parse_system_prompt(&json!({ "system_prompt": 42 })), None);
    }

    #[test]
    fn normalize_prompt_maps_blank_expansion_to_none() {
        // Guards exec's post-expansion path: an all-whitespace/empty include
        // stores None, not Some(""), matching the raw-arg semantics.
        assert_eq!(normalize_prompt(Some("   \n ")), None);
        assert_eq!(normalize_prompt(Some("")), None);
        assert_eq!(normalize_prompt(None), None);
        assert_eq!(normalize_prompt(Some("  role  ")), Some("role"));
    }

    fn include_dirs() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        (tmp, ws, shared)
    }

    #[test]
    fn expand_passes_through_text_and_unrecognized_braces() {
        let prompt = "stay {{cool}} and {single} braced";
        assert_eq!(expand_prompt_includes(prompt, None, None).unwrap(), prompt);
    }

    #[test]
    fn expand_inlines_shared_and_ws_files_between_text() {
        let (_tmp, ws, shared) = include_dirs();
        std::fs::create_dir_all(shared.join("docs")).unwrap();
        std::fs::write(shared.join("docs/a.md"), "SHARED-RULES").unwrap();
        std::fs::write(ws.join("b.md"), "WS-RULES").unwrap();
        // Second marker has inner whitespace: `{{ $WS/b.md }}` must also work.
        let out = expand_prompt_includes(
            "Follow {{$SHARED/docs/a.md}} and {{ $WS/b.md }} always.",
            Some(&ws),
            Some(&shared),
        )
        .unwrap();
        assert_eq!(out, "Follow SHARED-RULES and WS-RULES always.");
    }

    #[test]
    fn expand_missing_include_is_hard_error() {
        let (_tmp, ws, shared) = include_dirs();
        let err =
            expand_prompt_includes("{{$SHARED/nope.md}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("$SHARED/nope.md"), "{err}");
    }

    #[test]
    fn expand_rejects_traversal_and_absolute_paths() {
        let (tmp, ws, shared) = include_dirs();
        std::fs::write(tmp.path().join("secret"), "s").unwrap();
        for p in ["{{$SHARED/../secret}}", "{{$WS//etc/passwd}}"] {
            let err = expand_prompt_includes(p, Some(&ws), Some(&shared)).unwrap_err();
            assert!(err.contains("escapes"), "{p}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn expand_rejects_symlink_escape() {
        let (tmp, ws, shared) = include_dirs();
        std::fs::write(tmp.path().join("outside.md"), "LEAK").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside.md"), shared.join("link.md")).unwrap();
        let err =
            expand_prompt_includes("{{$SHARED/link.md}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("escapes"), "{err}");
    }

    #[test]
    fn expand_errors_when_workspace_disabled() {
        let err = expand_prompt_includes("{{$SHARED/a.md}}", None, None).unwrap_err();
        assert!(err.contains("disabled"), "{err}");
    }

    #[test]
    fn expand_bare_alias_passes_through_verbatim() {
        // No trailing slash → not an include; must not error, stays literal.
        let (_tmp, ws, shared) = include_dirs();
        for p in [
            "{{$SHARED}}",
            "{{$WS}}",
            "{{$WSDL_URL}}",
            "{{$shared/x.md}}",
        ] {
            assert_eq!(
                expand_prompt_includes(p, Some(&ws), Some(&shared)).unwrap(),
                p,
                "{p}"
            );
        }
    }

    #[test]
    fn expand_empty_filename_is_hard_error() {
        let (_tmp, ws, shared) = include_dirs();
        let err = expand_prompt_includes("{{$SHARED/}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("missing filename"), "{err}");
    }

    #[test]
    fn expand_does_not_re_expand_included_content() {
        // Snapshot is single-pass: a marker inside an included file stays literal.
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("a.md"), "see {{$SHARED/b.md}}").unwrap();
        std::fs::write(shared.join("b.md"), "SECRET").unwrap();
        assert_eq!(
            expand_prompt_includes("{{$SHARED/a.md}}", Some(&ws), Some(&shared)).unwrap(),
            "see {{$SHARED/b.md}}"
        );
    }

    #[test]
    fn expand_handles_adjacent_and_repeated_markers() {
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("a.md"), "A").unwrap();
        std::fs::write(ws.join("b.md"), "B").unwrap();
        let out = expand_prompt_includes(
            "{{$SHARED/a.md}}{{$WS/b.md}}{{$SHARED/a.md}}",
            Some(&ws),
            Some(&shared),
        )
        .unwrap();
        assert_eq!(out, "ABA");
    }

    #[test]
    fn expand_size_cap_boundary_at_limit_passes() {
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("at.md"), "x".repeat(MAX_EXPANDED_PROMPT_BYTES)).unwrap();
        std::fs::write(
            shared.join("over.md"),
            "x".repeat(MAX_EXPANDED_PROMPT_BYTES + 1),
        )
        .unwrap();
        assert_eq!(
            expand_prompt_includes("{{$SHARED/at.md}}", Some(&ws), Some(&shared))
                .unwrap()
                .len(),
            MAX_EXPANDED_PROMPT_BYTES
        );
        let err =
            expand_prompt_includes("{{$SHARED/over.md}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("bytes"), "{err}");
    }

    #[test]
    fn expand_cap_is_not_applied_to_marker_free_prompts() {
        // A large plain prompt (no includes) was previously uncapped — stays so.
        let big = "x".repeat(MAX_EXPANDED_PROMPT_BYTES + 1);
        assert_eq!(expand_prompt_includes(&big, None, None).unwrap(), big);
    }

    #[test]
    fn expand_cap_counts_aggregate_across_multiple_includes() {
        // Two sub-cap files summing over the cap must be rejected.
        let (_tmp, ws, shared) = include_dirs();
        let half = "x".repeat(MAX_EXPANDED_PROMPT_BYTES * 2 / 3);
        std::fs::write(shared.join("a.md"), &half).unwrap();
        std::fs::write(shared.join("b.md"), &half).unwrap();
        let err =
            expand_prompt_includes("{{$SHARED/a.md}}{{$SHARED/b.md}}", Some(&ws), Some(&shared))
                .unwrap_err();
        assert!(err.contains("bytes"), "{err}");
    }

    #[test]
    fn expand_cap_counts_literal_text_once_an_include_fires() {
        // A tiny include plus a huge literal tail must not slip past the cap.
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("t.md"), "T").unwrap();
        let prompt = format!(
            "{{{{$SHARED/t.md}}}}{}",
            "x".repeat(MAX_EXPANDED_PROMPT_BYTES + 1)
        );
        let err = expand_prompt_includes(&prompt, Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("bytes"), "{err}");
    }

    #[test]
    fn expand_directory_target_is_error() {
        let (_tmp, ws, shared) = include_dirs();
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let err = expand_prompt_includes("{{$SHARED/sub}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("$SHARED/sub"), "{err}");
    }

    #[test]
    fn expand_non_utf8_include_is_error() {
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("bin.md"), [0xff, 0xfe, 0x00]).unwrap();
        let err =
            expand_prompt_includes("{{$SHARED/bin.md}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
    }

    #[test]
    fn expand_over_cap_file_reports_cap_not_utf8() {
        // Size check precedes UTF-8 decode: an over-cap multibyte file whose
        // final char would split at the read bound still reports the cap.
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("m.md"), "é".repeat(MAX_EXPANDED_PROMPT_BYTES)).unwrap();
        let err = expand_prompt_includes("{{$SHARED/m.md}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("bytes") && !err.contains("UTF-8"), "{err}");
    }

    #[test]
    fn expand_keeps_unclosed_marker_verbatim() {
        let prompt = "tail {{$SHARED/x.md";
        assert_eq!(expand_prompt_includes(prompt, None, None).unwrap(), prompt);
    }

    #[test]
    fn expand_empty_include_yields_empty_string() {
        // exec's post-expand trim then stores None, matching parse semantics.
        let (_tmp, ws, shared) = include_dirs();
        std::fs::write(shared.join("e.md"), "").unwrap();
        assert_eq!(
            expand_prompt_includes("{{$SHARED/e.md}}", Some(&ws), Some(&shared)).unwrap(),
            ""
        );
    }

    #[test]
    fn cap_message_does_not_tell_the_agent_to_terminate() {
        let msg = agent_cap_message(7, 7);
        // Must not tell agent to terminate (it can't); offers real paths instead.
        assert!(!msg.to_lowercase().contains("terminate an"));
        assert!(msg.contains("can't terminate"));
        assert!(msg.contains("ask_agent"));
        assert!(msg.contains("yourself"));
        assert!(msg.contains("7/7"));
    }

    #[test]
    fn ephemeral_caller_forces_both_flags_true_regardless_of_args() {
        // A fork can never spawn a non-ephemeral child, whatever its args.
        assert_eq!(resolve_cascade_flags(true, false, false), (true, true));
        assert_eq!(resolve_cascade_flags(true, true, false), (true, true));
        assert_eq!(resolve_cascade_flags(true, false, true), (true, true));
        assert_eq!(resolve_cascade_flags(true, true, true), (true, true));
    }

    #[test]
    fn persistent_caller_passes_args_through_unchanged() {
        // The override must not affect non-ephemeral callers.
        assert_eq!(resolve_cascade_flags(false, false, false), (false, false));
        assert_eq!(resolve_cascade_flags(false, true, false), (true, false));
        assert_eq!(resolve_cascade_flags(false, true, true), (true, true));
        // Auto-without-callback passes through; downstream validation rejects.
        assert_eq!(resolve_cascade_flags(false, false, true), (false, true));
    }
}
