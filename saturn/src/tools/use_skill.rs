//! use_skill tool — the only entry point to invoke a procedural skill.
//!
//! `mode`: **contextual** (default) forks inheriting the caller's history,
//! result as its turn output (like `ask_agent`); **isolated** forks with no
//! history; **inline** runs the procedure in the caller's own turn.
//! On the ephemeral deny-list — a skill fork can't invoke another skill.

use super::{Args, ToolContext, ToolOut};
use crate::db::{self, MessageSender};
use crate::events::{self, SystemEvent};
use crate::skills::load::LoadError;
use crate::skills::run::{SkillForkError, SkillForkParams};
use crate::skills::sync_wait::{self, SkillBlockOutcome};
use crate::skills::{self, invoke};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub fn tool() -> Tool {
    Tool::new("use_skill")
        .with_description(
            "Invoke a procedural skill by name. `mode` picks how it runs:\n\
             - \"contextual\" (default): a fork that inherits your current history runs the skill \
             and hands its result back to you. It can operate on what you've been doing (summarize \
             my work, review my code). Its execution doesn't clutter your history; only the result \
             returns. Bills for the inherited context, like delegating to a copy of yourself.\n\
             - \"isolated\": a bare fork that inherits NONE of your history runs the skill — a \
             clean room for self-contained skills that don't need your context.\n\
             - \"inline\": loads the procedure into your OWN context and you run it this turn (no \
             fork).\n\
             The fork mode blocks this turn and returns the skill's result directly; set \
             `background: true` to fire-and-forget instead.\n\
             Browse skills with `browse_skills`; inspect one with `read_skill`. Pass inputs as a \
             JSON object — they substitute the skill's `$name` / `$ARGUMENTS` placeholders.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The skill's name (as shown by `browse_skills`)."
                },
                "inputs": {
                    "type": "object",
                    "description": "Inputs object. Each key `k` substitutes the skill's `$k` placeholder; the whole object substitutes `$ARGUMENTS`. REQUIRED when the skill takes arguments (it declares an argument_hint or its body references `$` placeholders) — invoking such a skill with no inputs is rejected, as are inputs whose keys match none of the body's placeholders (they would all be dropped). Optional (and can be omitted) for skills that take no arguments. Check the skill's argument_hint via `read_skill`/`browse_skills`."
                },
                "mode": {
                    "type": "string",
                    "enum": ["isolated", "contextual", "inline"],
                    "description": "Default \"contextual\". contextual = a fork that inherits your history + the skill. isolated = a bare fork with no inherited history. inline = run the procedure in your own turn."
                },
                "background": {
                    "type": "boolean",
                    "description": "Default false. When true the fork runs fire-and-forget instead of blocking this turn. Not allowed with `inline`."
                }
            },
            "required": ["name"]
        }))
}

/// Rejects empty `inputs` when the skill takes args (hint or `$`-placeholders),
/// and non-empty inputs whose keys match none of the body's placeholders (the
/// render would silently drop them all). Argless skills always pass.
fn require_inputs_conflict(
    skill_name: &str,
    argument_hint: Option<&str>,
    body: &str,
    inputs: &Value,
) -> Option<String> {
    if !invoke::skill_takes_args(argument_hint, body) {
        return None;
    }
    if invoke::inputs_are_empty(inputs) {
        return Some(invoke::missing_inputs_error(
            skill_name,
            argument_hint,
            body,
        ));
    }
    invoke::unmatched_inputs_error(skill_name, body, inputs)
}

/// `background: true` only applies to fork modes — `inline` has no fork to
/// detach. Returns the rejection message when invalid, `None` otherwise.
fn background_mode_conflict(mode: &str, background: bool) -> Option<String> {
    if background && mode == "inline" {
        Some(
            "`background: true` is not valid with mode \"inline\" — inline runs in your own turn \
             and has no fork to background. Use \"contextual\" or \"isolated\"."
                .into(),
        )
    } else {
        None
    }
}

/// Resolves `mode`: default "contextual" (like `ask_agent`), "isolated"
/// (no history), or "inline" (runs in caller's turn). Rejects unknown values.
fn resolve_mode(args: &Value) -> Result<&str, String> {
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("contextual");
    if matches!(mode, "isolated" | "contextual" | "inline") {
        Ok(mode)
    } else {
        Err(format!(
            "Invalid mode '{}'. Use \"contextual\" (default), \"isolated\", or \"inline\".",
            mode
        ))
    }
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the skill to invoke).")?;
    let inputs = args.get("inputs").cloned().unwrap_or(Value::Null);
    let mode = resolve_mode(args)?;
    let background = args.bool_or("background", false);
    if let Some(err) = background_mode_conflict(mode, background) {
        return Err(err.into());
    }

    let root = Path::new(&ctx.skills.dir);
    let (skill, parsed) = skills::load::load_parsed(ctx.pool, root, name)
        .await
        .map_err(|e| match e {
            LoadError::NotFound => format!(
                "No skill named '{}'. Use `browse_skills` to see what's available.",
                name
            ),
            LoadError::Db(e) => format!("DB error looking up skill: {}", e),
            LoadError::Read(e) => format!("Failed to read skill '{}': {}", name, e),
            LoadError::Malformed(e) => format!("Skill '{}' is malformed: {}", name, e),
        })?;
    if skill.disable_model_invocation {
        return Err(format!(
            "Skill '{}' is marked user-invocation-only (disable-model-invocation) and can't be \
             invoked by an agent.",
            name
        )
        .into());
    }
    // Hint from the parsed file, not the DB row — same source as the body,
    // so an out-of-band SKILL.md edit can't make gate and render disagree.
    let hint = parsed.frontmatter.argument_hint.as_deref();
    if let Some(err) = require_inputs_conflict(name, hint, &parsed.body, &inputs) {
        return Err(err.into());
    }

    let rendered = invoke::render_body(&parsed.body, &inputs);
    let allowed = invoke::allowed_tools(&parsed.frontmatter);
    if mode == "inline" {
        events::emit(
            ctx.events,
            SystemEvent::SkillInvoked {
                caller_id: ctx.agent_id.to_string(),
                skill_name: name.to_string(),
                ephemeral: false,
                fork_id: None,
            },
        );
        let now = chrono::Utc::now().timestamp();
        if let Err(e) = db::bump_skill_usage(ctx.pool, ctx.agent_id, name, now).await {
            warn!(skill = %name, error = %e, "skill usage bump failed");
        }
        let tools_note = if allowed.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n(This skill is intended to use: {}.)",
                allowed.join(", ")
            )
        };
        return Ok(json!({
            "mode": "persistent",
            "skill": name,
            "procedure": format!("{}{}", rendered, tools_note),
            "note": format!("Execute the procedure above inline in your current turn. {}", invoke::BLOCK_GUIDANCE)
        }));
    }

    let caller = db::get_agent(ctx.pool, ctx.agent_id)
        .await
        .map_err(|e| format!("DB error loading caller: {}", e))?
        .ok_or("Calling agent not found.")?;
    // Model: skill effort → tier → resolved model; else inherit caller's model.
    let tier = invoke::effort_to_tier(skill.effort.as_deref());
    let model = match tier.map(|tier| ctx.resolved_tiers.resolve(Some(tier))) {
        Some(Ok(model)) => Some(model),
        _ => caller.model.clone(),
    };
    // Contextual forks inherit the caller's history up to its latest row.
    let snapshot = if mode == "contextual" {
        db::get_latest_history_rowid(ctx.pool, ctx.agent_id)
            .await
            .map_err(|e| format!("Failed to read caller snapshot: {}", e))?
    } else {
        None
    };

    // asker = calling agent, so the result returns as a CallbackResponse.
    let params = SkillForkParams {
        skill_name: name,
        rendered_body: &rendered,
        allowed_tools: &allowed,
        asker: MessageSender::Agent(ctx.agent_id.to_string()),
        caller_label: ctx.agent_id.to_string(),
        parent_agent_id: ctx.agent_id,
        snapshot,
        model: model.as_deref(),
        model_tier: if tier.is_none() {
            caller.model_tier.as_deref()
        } else {
            None
        },
        workstream: None,
        callback_ping_interval: ctx.config.callback_ping_interval_secs,
        skills_dir: &ctx.skills.dir,
        workspace_root: ctx.workspace.enabled.then_some(ctx.workspace.root.as_str()),
        bash_user: ctx.config.bash.user.as_deref(),
    };
    let (fork, callback) =
        match crate::skills::run::spawn_skill_fork(ctx.pool, ctx.events, params).await {
            Ok(created) => created,
            Err(SkillForkError::Create(m)) => return Err(m.into()),
            Err(SkillForkError::Setup { fork_id, msg }) => {
                stop_fork(ctx, &fork_id, "skill_setup_failed").await;
                return Err(msg.into());
            }
        };
    info!(
        agent_id = %ctx.agent_id,
        fork_id = %fork.id,
        callback_id = %callback.id,
        skill = %name,
        %mode,
        background,
        "use_skill: skill fork created"
    );
    if background {
        return Ok(json!({
            "status": "invoked",
            "mode": mode,
            "skill": name,
            "fork_id": fork.id,
            "callback_id": callback.id,
            "note": "Skill running in a background fork. Continue with other work; the result arrives as a CallbackResponse message. The fork terminates after returning its result."
        }));
    }

    let backstop_secs =
        effective_sync_backstop_secs(ctx.skills.sync_timeout_secs, ctx.config.bash.max_timeout_ms);
    let mut response = await_fork(ctx, name, &fork.id, &callback.id, backstop_secs).await?;
    response["mode"] = json!(mode);
    response["skill"] = json!(name);
    Ok(response)
}

/// Blocks the caller's turn until its skill fork resolves or times out.
async fn await_fork(
    ctx: &ToolContext<'_>,
    name: &str,
    fork_id: &str,
    callback_id: &str,
    backstop_secs: u64,
) -> ToolOut {
    // Parking frees a dispatch slot and suppresses redundant inbox delivery.
    // Interrupt/stop drops the guard; the fork still auto-terminates itself.
    let _guard = sync_wait::ParkGuard::new(ctx.sync_parked.clone(), callback_id.to_string());
    let started = Instant::now();
    let outcome = sync_wait::block_for_skill_result(
        ctx.pool,
        callback_id,
        Duration::from_secs(backstop_secs),
        Duration::from_millis(ctx.skills.sync_poll_interval_ms),
    )
    .await;
    let elapsed_ms = started.elapsed().as_millis();
    info!(
        agent_id = %ctx.agent_id,
        fork_id,
        skill = name,
        elapsed_ms,
        "use_skill: fork wait finished"
    );
    match outcome {
        SkillBlockOutcome::Fulfilled(payload) => {
            // Only the callback marker identifies a runtime envelope.
            let blocked = db::skill_step_blocked(ctx.pool, callback_id)
                .await
                .map_err(|e| format!("Reading skill outcome: {e}"))?;
            if !blocked {
                return Ok(json!({"status": "completed", "result": payload}));
            }
            serde_json::from_str::<Value>(payload.as_deref().unwrap_or_default())
                .ok()
                .filter(Value::is_object)
                .ok_or_else(|| "Invalid skill recovery result".into())
        }
        SkillBlockOutcome::Failed => Err(format!(
            "Skill '{}' did not complete: the fork terminated without returning a result.",
            name
        )
        .into()),
        SkillBlockOutcome::TimedOut => {
            warn!(
                agent_id = %ctx.agent_id,
                fork_id,
                skill = name,
                timeout_secs = backstop_secs,
                "use_skill: skill timed out; terminating fork"
            );
            stop_fork(ctx, fork_id, "skill_sync_timeout").await;
            Err(format!(
                "Skill '{}' timed out after {}s and was stopped.",
                name, backstop_secs
            )
            .into())
        }
        SkillBlockOutcome::Vanished => Err(format!(
            "Skill '{}': its result record disappeared before completion.",
            name
        )
        .into()),
        SkillBlockOutcome::DbError(e) => {
            Err(format!("DB error while awaiting skill '{}': {}", name, e).into())
        }
    }
}

/// Terminates a fork that failed setup or timed out, so it is not orphaned.
async fn stop_fork(ctx: &ToolContext<'_>, fork_id: &str, reason: &str) {
    let stopped = crate::lifecycle::terminate(
        ctx.pool,
        ctx.events,
        ctx.workspace,
        ctx.interrupt_map,
        fork_id,
        reason,
    )
    .await;
    if let Err(e) = stopped {
        warn!(%fork_id, reason, cleanup_error = %e, "use_skill: fork termination failed");
    }
}

/// The parked-caller backstop must outlive a max-length bash call inside the
/// fork regardless of operator config; floor = bash max + one minute of slack.
fn effective_sync_backstop_secs(sync_timeout_secs: u64, bash_max_timeout_ms: u64) -> u64 {
    sync_timeout_secs.max(bash_max_timeout_ms / 1000 + 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use crate::tools::test_rig::{ok, Rig};

    #[test]
    fn sync_backstop_floors_at_bash_max_plus_slack() {
        assert_eq!(effective_sync_backstop_secs(10, 900_000), 960);
        assert_eq!(effective_sync_backstop_secs(3600, 900_000), 3600);
        let cfg = crate::config::SkillsConfig::default();
        let bash = crate::config::BashConfig::default();
        assert!(
            effective_sync_backstop_secs(cfg.sync_timeout_secs, bash.max_timeout_ms) * 1000
                > bash.max_timeout_ms
        );
    }

    #[test]
    fn description_surfaces_modes_and_blocking() {
        let desc = tool().description.unwrap_or_default();
        for needle in [
            "isolated",
            "contextual",
            "inline",
            "inherits your current history",
            "inherits NONE of your history",
            "browse_skills",
            "blocks this turn",
            "background",
        ] {
            assert!(desc.contains(needle), "description must mention {needle:?}");
        }
    }

    #[test]
    fn mode_defaults_to_contextual_and_background_needs_a_fork() {
        for (args, mode) in [
            (json!({}), "contextual"),
            (json!({"name": "x"}), "contextual"),
            (json!({"mode": "contextual"}), "contextual"),
            (json!({"mode": "isolated"}), "isolated"),
            (json!({"mode": "inline"}), "inline"),
        ] {
            assert_eq!(resolve_mode(&args).unwrap(), mode, "{args}");
        }
        assert!(resolve_mode(&json!({"mode": "bogus"})).is_err());
        for (mode, background, rejected) in [
            ("contextual", true, false),
            ("isolated", true, false),
            ("inline", true, true),
            ("inline", false, false),
            ("contextual", false, false),
            ("isolated", false, false),
        ] {
            let conflict = background_mode_conflict(mode, background);
            assert_eq!(
                conflict.is_some(),
                rejected,
                "{mode} background={background}"
            );
        }
    }

    #[test]
    fn inputs_gate_rejects_missing_and_zero_match_inputs() {
        let err = require_inputs_conflict("relnotes", Some("[diff]"), "Process it", &Value::Null)
            .expect("args skill with null inputs must be rejected");
        assert!(err.contains("relnotes"));
        assert!(err.contains("requires inputs"));
        assert!(err.contains("[diff]"), "argument_hint must be surfaced");
        let ph = require_inputs_conflict("summarize", None, "Read $ARGUMENTS", &Value::Null)
            .expect("placeholder skill with no inputs must be rejected");
        assert!(!ph.contains("Expected arguments"));
        let body = "Write $title with $content";
        let zero_match = json!({"target_file": "f", "instruction": "i"});
        let err = require_inputs_conflict("write_memory", None, body, &zero_match)
            .expect("zero-match inputs must be rejected");
        assert!(err.contains("$title, $content"));

        for (name, hint, body, inputs, rejected) in [
            ("relnotes", Some("[diff]"), "Process it", json!({}), true),
            ("cleanup", None, "Just tidy up.", Value::Null, false),
            ("cleanup", Some("  "), "Tidy.", json!({}), false),
            (
                "relnotes",
                Some("[diff]"),
                "Process $diff",
                json!({"diff": "x"}),
                false,
            ),
            // A bare-string $ARGUMENTS payload satisfies the gate.
            (
                "summarize",
                None,
                "Read $ARGUMENTS",
                json!("the diff"),
                false,
            ),
            // One matching key is enough; extras are fine.
            (
                "write_memory",
                None,
                body,
                json!({"title": "t", "x": 1}),
                false,
            ),
            // $ARGUMENTS bodies accept arbitrary keys.
            ("s", None, "Read $ARGUMENTS", json!({"whatever": 1}), false),
        ] {
            let conflict = require_inputs_conflict(name, hint, body, &inputs);
            assert_eq!(conflict.is_some(), rejected, "{name} {body:?} {inputs}");
        }
    }

    /// A rig whose skills dir holds `tidy`, plus a caller agent id.
    async fn rig_with_skill(dir: &Path) -> (Rig, String) {
        let mut rig = Rig::empty().await;
        rig.config.skills.dir = dir.display().to_string();
        rig.config.skills.sync_poll_interval_ms = 5;
        let caller = test_support::agent(&rig.pool, "caller").await.id;
        let args = json!({"name": "tidy", "description": "Tidies.", "body": "Just tidy up."});
        ok(rig.run(&caller, "create_skill", args).await);
        (rig, caller)
    }

    #[tokio::test]
    async fn inline_and_background_calls_return_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (rig, caller) = rig_with_skill(dir.path()).await;

        let args = json!({"name": "tidy", "mode": "inline"});
        let inline = ok(rig.run(&caller, "use_skill", args).await);
        assert_eq!(inline["mode"], "persistent");
        assert_eq!(inline["skill"], "tidy");
        assert_eq!(inline["procedure"], "Just tidy up.");

        for mode in ["contextual", "isolated"] {
            let args = json!({"name": "tidy", "mode": mode, "background": true});
            let out = ok(rig.run(&caller, "use_skill", args).await);
            assert_eq!(out["status"], "invoked");
            assert_eq!(out["mode"], mode);
            assert_eq!(out["skill"], "tidy");
            let fork = db::get_agent(&rig.pool, out["fork_id"].as_str().unwrap());
            let fork = fork.await.unwrap().unwrap();
            assert_eq!(fork.ephemeral_parent_id, Some(caller.clone()));
            assert_eq!(
                fork.spawn_callback_id.as_deref(),
                out["callback_id"].as_str()
            );
        }
    }

    #[tokio::test]
    async fn unresolved_waits_error_and_only_a_timeout_stops_the_fork() {
        let dir = tempfile::tempdir().unwrap();
        let (rig, caller) = rig_with_skill(dir.path()).await;
        let args = json!({"name": "tidy", "background": true});
        let out = ok(rig.run(&caller, "use_skill", args).await);
        let (fork, callback) = (
            out["fork_id"].as_str().unwrap(),
            out["callback_id"].as_str().unwrap(),
        );
        let ctx = rig.ctx(&caller);
        let wait = |callback, secs| await_fork(&ctx, "tidy", fork, callback, secs);
        let stopped = || async {
            let agent = db::get_agent(&rig.pool, fork).await.unwrap().unwrap();
            agent.status == db::AgentStatus::Terminated
        };

        assert_eq!(
            wait("gone", 30).await.unwrap_err().0,
            "Skill 'tidy': its result record disappeared before completion."
        );
        assert!(!stopped().await);
        assert_eq!(
            wait(callback, 0).await.unwrap_err().0,
            "Skill 'tidy' timed out after 0s and was stopped."
        );
        assert!(stopped().await);
        // Terminating the fork failed its callback.
        assert_eq!(
            wait(callback, 30).await.unwrap_err().0,
            "Skill 'tidy' did not complete: the fork terminated without returning a result."
        );
    }
}
