//! spawn_agent tool - create new agents.

use super::{Args, ToolContext, ToolOut};
use crate::db::{self, Callback, Message, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::path::Path;
use tracing::debug;

/// Agent-facing spawn-cap refusal: unlike `AgentCapError`'s user-facing
/// Display, points at paths an agent can take (it has no terminate tool).
fn agent_cap_message(current: usize, max: usize) -> String {
    format!(
        "Agent cap reached: {current}/{max} persistent agents. You can't terminate agents to make \
         room (only the user can). Instead: do the task yourself, delegate to an existing agent, or \
         use an ephemeral `ask_agent` fork (doesn't count against the cap). Ask the user to free a \
         slot or raise the cap only if the work needs a new persistent agent."
    )
}

/// Resolves (request_callback, auto_terminate_after_callback); forces both
/// true for ephemeral callers so the child cascade-terminates with it.
fn resolve_cascade_flags(is_ephemeral: bool, callback: bool, auto_terminate: bool) -> (bool, bool) {
    (is_ephemeral || callback, is_ephemeral || auto_terminate)
}

/// Trims and drops blank → `None`; shared by the raw-arg and post-expansion
/// paths so a blank field never stores an empty addendum.
fn normalize_prompt(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// Normalizes the optional `system_prompt` arg before include expansion.
fn parse_system_prompt(args: &Value) -> Option<&str> {
    normalize_prompt(args.opt_str("system_prompt"))
}

/// Cap on the expanded system prompt; keeps includes from bloating every turn.
/// Only enforced once an include actually expands, so plain prompts stay uncapped.
const MAX_EXPANDED_PROMPT_BYTES: usize = 64 * 1024;

/// Expands `{{$SHARED/<file>}}` / `{{$WS/<file>}}` markers by inlining file
/// contents once at spawn (snapshot); any other `{{...}}` passes verbatim.
fn expand_prompt_includes(
    prompt: &str,
    workspace_dir: Option<&Path>,
    shared_dir: Option<&Path>,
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
            enforce_prompt_cap(out.as_bytes())?;
        } else if let Some(rel) = inner.strip_prefix("$WS/") {
            out.push_str(&read_include("$WS", workspace_dir, rel)?);
            expanded_any = true;
            enforce_prompt_cap(out.as_bytes())?;
        } else {
            out.push_str(&rest[start..start + 2 + end + 2]);
        }
        rest = &rest[start + 2 + end + 2..];
    }
    out.push_str(rest);
    // Once any include fired, the whole expansion is capped — including literal
    // text before/between/after markers that the per-include checks skip.
    if expanded_any {
        enforce_prompt_cap(out.as_bytes())?;
    }
    Ok(out)
}

fn enforce_prompt_cap(out: &[u8]) -> Result<(), String> {
    if out.len() > MAX_EXPANDED_PROMPT_BYTES {
        return Err(format!(
            "Expanded system_prompt exceeds {MAX_EXPANDED_PROMPT_BYTES} bytes. Trim the included files."
        ));
    }
    Ok(())
}

/// Reads one include target with lexical + open-then-verify containment under
/// `base`, bounding the per-file read so no single file can OOM the process.
fn read_include(alias: &str, base: Option<&Path>, rel: &str) -> Result<String, String> {
    let Some(base) = base else {
        return Err(format!(
            "Include {alias}/{rel} unavailable: workspace isolation is disabled on this canvas"
        ));
    };
    if rel.is_empty() {
        return Err(format!("Include {alias}/ rejected: missing filename"));
    }
    let rel_path = Path::new(rel);
    let lexical_ok = rel_path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !lexical_ok {
        return Err(format!(
            "Include {alias}/{rel} rejected: path escapes {alias}"
        ));
    }
    let bytes = super::skill_body::read_contained_file(base, rel_path).map_err(|e| {
        if e.contains("outside") {
            format!("Include {alias}/{rel} rejected: path escapes {alias}")
        } else {
            format!("Include {alias}/{rel} failed: {e}")
        }
    })?;
    enforce_prompt_cap(&bytes)?;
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
                    "description": "Idle timeout in seconds before auto-termination. 0 = never auto-terminate (immortal). Omit for global default. Keep a finite timeout on a writer/reviewer you will need for repairs; it keeps counting while the user is away."
                },
                "auto_terminate_after_callback": {
                    "type": "boolean",
                    "description": "If true, the child terminates automatically after it fulfills the spawn callback. Use for one-shot workers (test run, single research query) so they don't linger idle. Requires request_callback=true."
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let title = args.req_str("title")?;
    // Titles are the addressable identity for ask_agent/send_message: must be
    // unique across active agents and not collide with a user display_name.
    db::validate_agent_title(title)?;
    db::check_agent_name_available(ctx.pool, title).await?;
    let message = args.req_str("message")?;
    let prompt = parse_system_prompt(args).map(str::to_owned);
    let workspace = ctx.workspace_dir.map(Path::to_path_buf);
    let shared = ctx.shared_dir.map(Path::to_path_buf);
    let expanded_prompt =
        super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
            prompt
                .map(|sp| expand_prompt_includes(&sp, workspace.as_deref(), shared.as_deref()))
                .transpose()
        })
        .await??;
    // Expanded-to-blank (e.g. an empty include) stores None, not an empty addendum.
    let system_prompt = normalize_prompt(expanded_prompt.as_deref());

    // Must run before the auto_terminate check below.
    let (request_callback, auto_terminate_after_callback) = resolve_cascade_flags(
        ctx.ephemeral_parent_id.is_some(),
        args.bool_or("request_callback", false),
        args.bool_or("auto_terminate_after_callback", false),
    );
    // auto_terminate is keyed off fulfilling the spawn callback; without one
    // there's nothing to fulfill, so it would silently no-op.
    if auto_terminate_after_callback && !request_callback {
        return Err("auto_terminate_after_callback=true requires request_callback=true".into());
    }

    let sender_workstream = db::get_agent(ctx.pool, ctx.agent_id)
        .await?
        .and_then(|agent| agent.workstream);
    debug!(
        parent_id = %ctx.agent_id,
        child_title = %title,
        parent_workstream = ?sender_workstream,
        request_callback,
        auto_terminate_after_callback,
        "spawn_agent: spawning child"
    );
    let model = ctx.resolved_tiers.resolve(args.opt_str("model_tier"))?;

    // Cap gate, same rail as POST /agents; applies whenever limits are enabled.
    if ctx.limits.enabled {
        match db::check_persistent_agent_cap(ctx.pool, ctx.limits.max_persistent_agents).await {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return Err(e.into()),
            Err(db::AgentCapError::Reached { current, max }) => {
                return Err(agent_cap_message(current, max).into());
            }
        }
    }

    let agent = db::create_agent(
        ctx.pool,
        db::NewAgent {
            role: args.opt_str("role"),
            parent_id: Some(ctx.agent_id),
            idle_timeout_secs: args.opt_i64("idle_timeout_secs"),
            system_prompt,
            model: Some(&model),
            auto_terminate_after_callback,
            ..db::NewAgent::new(title)
        },
    )
    .await?;
    // Workspace dir chowned to bash.user (isolation enabled) for sudo-free git/npm.
    if let Some(shared_dir) = ctx.shared_dir {
        let agent_dir = shared_dir
            .parent()
            .unwrap_or(Path::new("/workspace"))
            .join("agents")
            .join(&agent.id);
        let user = ctx.config.bash.user.as_deref();
        if let Err(e) =
            crate::workspace::ensure_live_agent_dir(ctx.pool, &agent_dir, &agent.id, user).await
        {
            tracing::warn!(
                "Failed to create workspace for spawned agent {}: {}",
                agent.id,
                e
            );
        }
    }
    events::emit(ctx.events, SystemEvent::agent_spawned(&agent));

    let ping_interval = ctx.config.callback_ping_interval_secs;
    let expected_wait = args
        .opt_u64("expected_wait_secs")
        .unwrap_or(ping_interval)
        .max(ping_interval);
    let (callback, msg) = write_spawn_task(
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
    .map_err(|e| format!("Failed to write spawn task: {}", e))?;

    // Emit only after commit so observers never react to a row that could roll back.
    if let Some(callback) = &callback {
        events::emit(ctx.events, SystemEvent::callback_created(callback));
    }
    events::emit_message_sent(ctx.events, &msg);

    let mut response = json!({
        "status": "spawned",
        "agent_id": agent.id,
        "title": agent.title
    });
    if let Some(callback) = callback {
        response["callback_id"] = json!(callback.id);
        response["note"] = json!("Child must respond with this callback_id");
    }
    Ok(response)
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
            db::NewCallback::new(&sender, Some(child_id), expected_wait),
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
        db::NewMessage {
            msg_type,
            workstream,
            callback_id: callback.as_ref().map(|c| c.id.as_str()),
            ..db::NewMessage::new(&sender, child_id, message)
        },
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
    use crate::test_support;
    use crate::tools::test_rig::{err, ok, Rig};
    use crate::tools::ToolContext;
    use serde_json::json;
    use std::fs;

    /// Obligation + task commit atomically, so the child is never pingable
    /// with an empty inbox and never prematurely fulfills its spawn callback.
    #[tokio::test]
    async fn write_spawn_task_atomic_obligation_is_not_pingable() {
        let pool = test_support::pool().await;
        let parent = test_support::agent(&pool, "parent").await;
        let child = db::create_agent(
            &pool,
            db::NewAgent {
                parent_id: Some(&parent.id),
                auto_terminate_after_callback: true,
                ..db::NewAgent::new("child")
            },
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
            db::NewMessage {
                msg_type: MessageType::System,
                ..db::NewMessage::new(
                    &MessageSender::System,
                    &child.id,
                    "SYSTEM REMINDER: unfulfilled callbacks",
                )
            },
        )
        .await
        .unwrap();
        let next = db::get_next_message(&pool, &child.id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.msg_type, MessageType::CallbackRequest);
        assert_eq!(next.payload, "review this PR");
    }

    /// `request_callback=false`: plain Standard task, no obligation.
    #[tokio::test]
    async fn write_spawn_task_without_callback_writes_standard() {
        let pool = test_support::pool().await;
        let parent = test_support::agent(&pool, "parent").await;
        let child = db::create_agent(
            &pool,
            db::NewAgent {
                parent_id: Some(&parent.id),
                ..db::NewAgent::new("child")
            },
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

    #[tokio::test]
    async fn exec_emits_spawn_events_and_forces_the_fork_cascade() {
        let rig = Rig::empty().await;
        let caller = test_support::agent(&rig.pool, "caller").await.id;
        let mut rx = rig.events.subscribe();
        let orphan = json!({"title": "t0", "message": "m", "auto_terminate_after_callback": true});
        assert_eq!(
            err(rig.run(&caller, "spawn_agent", orphan).await),
            "auto_terminate_after_callback=true requires request_callback=true"
        );

        let args = json!({"title": "kid", "message": "do it", "request_callback": true});
        let out = ok(rig.run(&caller, "spawn_agent", args).await);
        let (child, callback) = (&out["agent_id"], &out["callback_id"]);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(serde_json::to_value(event).unwrap());
        }
        let spawned = json!({
            "type": "agent_spawned", "ephemeral_parent_id": null, "id": child,
            "parent_id": caller, "title": "kid", "role": null, "avatar_path": null,
        });
        let created =
            json!({"type": "callback_created", "id": callback, "from": caller, "to": child});
        assert!(events.contains(&spawned), "{events:?}");
        assert!(events.contains(&created), "{events:?}");

        let fork = ToolContext {
            ephemeral_parent_id: Some("parent"),
            ..rig.ctx(&caller)
        };
        let args = json!({"title": "forked", "message": "m"});
        let out = ok(crate::tools::execute_tool(&fork, "spawn_agent", &args).await);
        let child = out["agent_id"].as_str().unwrap();
        let row = db::get_agent(&rig.pool, child).await.unwrap().unwrap();
        assert!(row.auto_terminate_after_callback);
        assert_eq!(
            row.spawn_callback_id.as_deref(),
            out["callback_id"].as_str()
        );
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
    fn system_prompt_is_trimmed_and_blank_or_mistyped_is_none() {
        for (args, expected) in [
            (
                json!({"system_prompt": "Always answer in haiku."}),
                Some("Always answer in haiku."),
            ),
            (json!({"system_prompt": "   "}), None),
            (json!({"system_prompt": ""}), None),
            (json!({}), None),
            (json!({"system_prompt": "  be terse  "}), Some("be terse")),
            // Wrong-typed value is treated as absent, not a spawn error.
            (json!({"system_prompt": 42}), None),
        ] {
            assert_eq!(parse_system_prompt(&args), expected, "{args}");
        }
        // An all-whitespace/empty expansion stores None, not Some("").
        for (raw, expected) in [
            (Some("   \n "), None),
            (Some(""), None),
            (None, None),
            (Some("  role  "), Some("role")),
        ] {
            assert_eq!(normalize_prompt(raw), expected, "{raw:?}");
        }
    }

    #[test]
    fn expand_prompt_includes_cases() {
        let max = MAX_EXPANDED_PROMPT_BYTES;
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let shared = tmp.path().join("shared");
        fs::create_dir_all(shared.join("docs")).unwrap();
        fs::create_dir_all(shared.join("sub")).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let shared_files: [(&str, Vec<u8>); 12] = [
            ("docs/a.md", b"SHARED-RULES".to_vec()),
            ("nested.md", b"see {{$SHARED/secret.md}}".to_vec()),
            ("secret.md", b"SECRET".to_vec()),
            ("rep-a.md", b"A".to_vec()),
            ("at.md", vec![b'x'; max]),
            ("over.md", vec![b'x'; max + 1]),
            ("two-thirds-1.md", vec![b'x'; max * 2 / 3]),
            ("two-thirds-2.md", vec![b'x'; max * 2 / 3]),
            ("t.md", b"T".to_vec()),
            ("bin.md", vec![0xff, 0xfe, 0x00]),
            ("m.md", "é".repeat(max).into_bytes()),
            ("e.md", Vec::new()),
        ];
        for (name, bytes) in shared_files {
            fs::write(shared.join(name), bytes).unwrap();
        }
        fs::write(ws.join("b.md"), "WS-RULES").unwrap();
        fs::write(ws.join("rep-b.md"), "B").unwrap();
        fs::write(tmp.path().join("secret"), "s").unwrap();
        fs::write(tmp.path().join("outside.md"), "LEAK").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside.md"), shared.join("link.md")).unwrap();

        let big = "x".repeat(max + 1);
        let tail = format!("{{{{$SHARED/t.md}}}}{big}");
        let ok = |s: &str| Ok(s.to_string());
        let cases: Vec<(&str, bool, Result<String, &str>)> = vec![
            (
                "stay {{cool}} and {single} braced",
                false,
                ok("stay {{cool}} and {single} braced"),
            ),
            // Inner whitespace in `{{ $WS/b.md }}` is accepted.
            (
                "Follow {{$SHARED/docs/a.md}} and {{ $WS/b.md }} always.",
                true,
                ok("Follow SHARED-RULES and WS-RULES always."),
            ),
            ("{{$SHARED/nope.md}}", true, Err("$SHARED/nope.md")),
            ("{{$SHARED/../secret}}", true, Err("escapes")),
            ("{{$WS//etc/passwd}}", true, Err("escapes")),
            ("{{$SHARED/link.md}}", true, Err("escapes")),
            ("{{$SHARED/a.md}}", false, Err("disabled")),
            // No trailing slash or wrong case: not an include, stays literal.
            ("{{$SHARED}}", true, ok("{{$SHARED}}")),
            ("{{$WS}}", true, ok("{{$WS}}")),
            ("{{$WSDL_URL}}", true, ok("{{$WSDL_URL}}")),
            ("{{$shared/x.md}}", true, ok("{{$shared/x.md}}")),
            ("{{$SHARED/}}", true, Err("missing filename")),
            // Single pass: a marker inside an included file stays literal.
            (
                "{{$SHARED/nested.md}}",
                true,
                ok("see {{$SHARED/secret.md}}"),
            ),
            (
                "{{$SHARED/rep-a.md}}{{$WS/rep-b.md}}{{$SHARED/rep-a.md}}",
                true,
                ok("ABA"),
            ),
            ("{{$SHARED/at.md}}", true, Ok("x".repeat(max))),
            ("{{$SHARED/over.md}}", true, Err("bytes")),
            // A large marker-free prompt is uncapped.
            (big.as_str(), false, Ok(big.clone())),
            // Sub-cap includes summing over the cap are rejected.
            (
                "{{$SHARED/two-thirds-1.md}}{{$SHARED/two-thirds-2.md}}",
                true,
                Err("bytes"),
            ),
            // Literal text counts toward the cap once an include fires.
            (tail.as_str(), true, Err("bytes")),
            ("{{$SHARED/sub}}", true, Err("$SHARED/sub")),
            ("{{$SHARED/bin.md}}", true, Err("UTF-8")),
            ("tail {{$SHARED/x.md", false, ok("tail {{$SHARED/x.md")),
            // An empty include expands to "", which exec then stores as None.
            ("{{$SHARED/e.md}}", true, ok("")),
        ];
        for (prompt, isolated, expected) in cases {
            let dirs = isolated.then_some((ws.as_path(), shared.as_path()));
            let got = expand_prompt_includes(prompt, dirs.map(|d| d.0), dirs.map(|d| d.1));
            match expected {
                Ok(out) => assert_eq!(got.as_deref(), Ok(out.as_str()), "{prompt:.80}"),
                Err(needle) => {
                    let err = got.unwrap_err();
                    assert!(err.contains(needle), "{prompt:.80}: {err}");
                }
            }
        }
        // The size check precedes UTF-8 decode, so a multibyte over-cap file
        // whose last char splits at the read bound still reports the cap.
        let err = expand_prompt_includes("{{$SHARED/m.md}}", Some(&ws), Some(&shared)).unwrap_err();
        assert!(err.contains("bytes") && !err.contains("UTF-8"), "{err}");
    }

    #[tokio::test]
    async fn exec_refuses_a_spawn_at_the_agent_cap() {
        let mut rig = Rig::empty().await;
        rig.config.limits.enabled = true;
        rig.config.limits.max_persistent_agents = 1;
        let caller = test_support::agent(&rig.pool, "caller").await.id;
        let args = json!({"title": "kid", "message": "m"});
        let refused = err(rig.run(&caller, "spawn_agent", args).await);
        assert_eq!(refused, agent_cap_message(1, 1));
        assert_eq!(db::count_persistent_agents(&rig.pool).await.unwrap(), 1);
    }

    #[test]
    fn cap_message_does_not_tell_the_agent_to_terminate() {
        let msg = agent_cap_message(7, 7);
        assert!(!msg.to_lowercase().contains("terminate an"));
        assert!(msg.contains("can't terminate"));
        assert!(msg.contains("ask_agent"));
        assert!(msg.contains("yourself"));
        assert!(msg.contains("7/7"));
    }

    #[test]
    fn ephemeral_caller_forces_both_flags_and_persistent_passes_through() {
        for callback in [false, true] {
            for auto in [false, true] {
                // A fork can never spawn a non-ephemeral child, whatever its args.
                assert_eq!(resolve_cascade_flags(true, callback, auto), (true, true));
                // Auto-without-callback passes through; exec rejects it after.
                assert_eq!(
                    resolve_cascade_flags(false, callback, auto),
                    (callback, auto)
                );
            }
        }
    }
}
