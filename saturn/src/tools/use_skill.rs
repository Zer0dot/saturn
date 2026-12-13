//! use_skill tool — the only entry point to invoke a procedural skill.
//!
//! `mode`: **contextual** (default) forks inheriting the caller's history,
//! result as its turn output (like `ask_agent`); **isolated** forks with no
//! history; **inline** runs the procedure in the caller's own turn.
//! On the ephemeral deny-list — a skill fork can't invoke another skill.

use super::{ToolContext, ToolResult};
use crate::db::{self, MessageSender};
use crate::events::{self, SystemEvent};
use crate::skills::load::LoadError;
use crate::skills::run::{SkillForkError, SkillForkParams};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }

    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the skill to invoke).".into());
    };
    let inputs = args.get("inputs").cloned().unwrap_or(Value::Null);
    let mode = match resolve_mode(args) {
        Ok(m) => m,
        Err(e) => return ToolResult::Error(e),
    };
    let background = args
        .get("background")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(err) = background_mode_conflict(mode, background) {
        return ToolResult::Error(err);
    }

    let root = Path::new(&ctx.skills.dir);
    let (skill, parsed) = match skills::load::load_parsed(ctx.pool, root, name).await {
        Ok(pair) => pair,
        Err(LoadError::NotFound) => {
            return ToolResult::Error(format!(
                "No skill named '{}'. Use `browse_skills` to see what's available.",
                name
            ));
        }
        Err(LoadError::Db(e)) => {
            return ToolResult::Error(format!("DB error looking up skill: {}", e))
        }
        Err(LoadError::Read(e)) => {
            return ToolResult::Error(format!("Failed to read skill '{}': {}", name, e))
        }
        Err(LoadError::Malformed(e)) => {
            return ToolResult::Error(format!("Skill '{}' is malformed: {}", name, e))
        }
    };

    if skill.disable_model_invocation {
        return ToolResult::Error(format!(
            "Skill '{}' is marked user-invocation-only (disable-model-invocation) and can't be \
             invoked by an agent.",
            name
        ));
    }

    // Hint from the parsed file, not the DB row — same source as the body,
    // so an out-of-band SKILL.md edit can't make gate and render disagree.
    if let Some(err) = require_inputs_conflict(
        name,
        parsed.frontmatter.argument_hint.as_deref(),
        &parsed.body,
        &inputs,
    ) {
        return ToolResult::Error(err);
    }

    let rendered = invoke::render_body(&parsed.body, &inputs);
    let allowed = invoke::allowed_tools(&parsed.frontmatter);

    if mode == "inline" {
        // Inline hands back the procedure so the caller runs it this turn, not next.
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
        return ToolResult::Success(json!({
            "mode": "persistent",
            "skill": name,
            "procedure": format!("{}{}", rendered, tools_note),
            "note": format!("Execute the procedure above inline in your current turn. {}", invoke::BLOCK_GUIDANCE)
        }));
    }

    // Fork modes (isolated | contextual): fork, answer is its turn output.
    let caller = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a,
        Ok(None) => return ToolResult::Error("Calling agent not found.".into()),
        Err(e) => return ToolResult::Error(format!("DB error loading caller: {}", e)),
    };

    // Model: skill effort → tier → resolved model; else inherit caller's model.
    let model: Option<String> = match invoke::effort_to_tier(skill.effort.as_deref()) {
        Some(tier) => match ctx.resolved_tiers.resolve(Some(tier)) {
            Ok(m) => Some(m),
            Err(_) => caller.model.clone(),
        },
        None => caller.model.clone(),
    };

    // Snapshot bound: isolated → None; contextual → caller's latest history
    // rowid (None if no history yet), inheriting up to that point + skill body.
    let snapshot = if mode == "contextual" {
        match db::get_latest_history_rowid(ctx.pool, ctx.agent_id).await {
            Ok(r) => r,
            Err(e) => return ToolResult::Error(format!("Failed to read caller snapshot: {}", e)),
        }
    } else {
        None
    };

    // Spawn + seed + wire via the shared helper (same path the REST endpoint
    // uses); asker = calling agent, so the result returns as a CallbackResponse.
    let params = SkillForkParams {
        skill_name: name,
        rendered_body: &rendered,
        allowed_tools: &allowed,
        asker: MessageSender::Agent(ctx.agent_id.to_string()),
        caller_label: ctx.agent_id.to_string(),
        parent_agent_id: ctx.agent_id,
        snapshot,
        model: model.as_deref(),
        model_tier: if invoke::effort_to_tier(skill.effort.as_deref()).is_none() {
            caller.model_tier.as_deref()
        } else {
            None
        },
        workstream: None,
        callback_ping_interval: ctx.config.callback_ping_interval_secs,
        skills_dir: &ctx.skills.dir,
        workspace_root: if ctx.workspace.enabled {
            Some(ctx.workspace.root.as_str())
        } else {
            None
        },
        bash_user: ctx.config.bash.user.as_deref(),
    };
    match crate::skills::run::spawn_skill_fork(ctx.pool, ctx.events, params).await {
        Ok((fork, callback)) => {
            if background {
                info!(
                    agent_id = %ctx.agent_id,
                    fork_id = %fork.id,
                    callback_id = %callback.id,
                    skill = %name,
                    %mode,
                    "use_skill: background skill fork created and dispatched"
                );
                return ToolResult::Success(json!({
                    "status": "invoked",
                    "mode": mode,
                    "skill": name,
                    "fork_id": fork.id,
                    "callback_id": callback.id,
                    "note": "Skill running in a background fork. Continue with other work; the result arrives as a CallbackResponse message. The fork terminates after returning its result."
                }));
            }

            // Park until the fork's callback resolves: frees a dispatch slot,
            // suppresses redundant inbox delivery. Interrupt/stop drops the
            // guard to cancel waiting; the fork still auto-terminates itself.
            let backstop_secs = effective_sync_backstop_secs(
                ctx.skills.sync_timeout_secs,
                ctx.config.bash.max_timeout_ms,
            );
            let timeout = Duration::from_secs(backstop_secs);
            let poll = Duration::from_millis(ctx.skills.sync_poll_interval_ms);
            info!(
                agent_id = %ctx.agent_id,
                fork_id = %fork.id,
                callback_id = %callback.id,
                skill = %name,
                %mode,
                timeout_secs = backstop_secs,
                "use_skill: parking caller until skill fork returns"
            );
            let _guard =
                skills::sync_wait::ParkGuard::new(ctx.sync_parked.clone(), callback.id.clone());
            let started = Instant::now();
            let outcome =
                skills::sync_wait::block_for_skill_result(ctx.pool, &callback.id, timeout, poll)
                    .await;
            let elapsed_ms = started.elapsed().as_millis();
            match outcome {
                skills::sync_wait::SkillBlockOutcome::Fulfilled(payload) => {
                    info!(
                        agent_id = %ctx.agent_id,
                        fork_id = %fork.id,
                        skill = %name,
                        outcome = "fulfilled",
                        elapsed_ms,
                        "use_skill: skill returned"
                    );
                    // Only the callback marker identifies a runtime envelope.
                    let mut response = match db::skill_step_blocked(ctx.pool, &callback.id).await {
                        Ok(false) => json!({"status": "completed", "result": payload}),
                        Ok(true) => match serde_json::from_str::<Value>(
                            payload.as_deref().unwrap_or_default(),
                        ) {
                            Ok(value) if value.is_object() => value,
                            _ => return ToolResult::Error("Invalid skill recovery result".into()),
                        },
                        Err(e) => return ToolResult::Error(format!("Reading skill outcome: {e}")),
                    };
                    response["mode"] = json!(mode);
                    response["skill"] = json!(name);
                    ToolResult::Success(response)
                }
                skills::sync_wait::SkillBlockOutcome::Failed => {
                    info!(
                        agent_id = %ctx.agent_id,
                        fork_id = %fork.id,
                        skill = %name,
                        outcome = "failed",
                        elapsed_ms,
                        "use_skill: skill fork failed"
                    );
                    ToolResult::Error(format!(
                        "Skill '{}' did not complete: the fork terminated without returning a result.",
                        name
                    ))
                }
                skills::sync_wait::SkillBlockOutcome::TimedOut => {
                    warn!(
                        agent_id = %ctx.agent_id,
                        fork_id = %fork.id,
                        skill = %name,
                        timeout_secs = backstop_secs,
                        "use_skill: skill timed out; terminating fork"
                    );
                    if let Err(e) = crate::lifecycle::terminate(
                        ctx.pool,
                        ctx.events,
                        ctx.workspace,
                        ctx.interrupt_map,
                        &fork.id,
                        "skill_sync_timeout",
                    )
                    .await
                    {
                        warn!(fork_id = %fork.id, cleanup_error = %e, "skill timeout: fork termination failed");
                    }
                    ToolResult::Error(format!(
                        "Skill '{}' timed out after {}s and was stopped.",
                        name, backstop_secs
                    ))
                }
                skills::sync_wait::SkillBlockOutcome::Vanished => ToolResult::Error(format!(
                    "Skill '{}': its result record disappeared before completion.",
                    name
                )),
                skills::sync_wait::SkillBlockOutcome::DbError(e) => {
                    ToolResult::Error(format!("DB error while awaiting skill '{}': {}", name, e))
                }
            }
        }
        Err(SkillForkError::Create(m)) => ToolResult::Error(m),
        Err(SkillForkError::Setup { fork_id, msg }) => {
            // Setup failed after fork creation — terminate to avoid an orphan.
            if let Err(e) = crate::lifecycle::terminate(
                ctx.pool,
                ctx.events,
                ctx.workspace,
                ctx.interrupt_map,
                &fork_id,
                "skill_setup_failed",
            )
            .await
            {
                tracing::warn!(fork_id = %fork_id, cleanup_error = %e, "skill fork cleanup failed");
            }
            ToolResult::Error(msg)
        }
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
    fn description_surfaces_all_three_modes() {
        let desc = tool().description.unwrap_or_default();
        for m in ["isolated", "contextual", "inline"] {
            assert!(desc.contains(m), "description must name the '{m}' mode");
        }
        assert!(
            desc.contains("inherits your current history"),
            "description must surface the contextual-mode value prop"
        );
        assert!(
            desc.contains("inherits NONE of your history"),
            "description must surface the isolated-mode value prop"
        );
        assert!(desc.contains("browse_skills"));
    }

    #[test]
    fn resolve_mode_defaults_to_contextual_keeps_isolated_selectable() {
        // Absent mode → contextual (the fork inherits the caller's history).
        assert_eq!(resolve_mode(&json!({})).unwrap(), "contextual");
        assert_eq!(resolve_mode(&json!({"name": "x"})).unwrap(), "contextual");
        assert_eq!(
            resolve_mode(&json!({"mode": "contextual"})).unwrap(),
            "contextual"
        );
        assert_eq!(
            resolve_mode(&json!({"mode": "isolated"})).unwrap(),
            "isolated"
        );
        assert_eq!(resolve_mode(&json!({"mode": "inline"})).unwrap(), "inline");
        assert!(resolve_mode(&json!({"mode": "bogus"})).is_err());
    }

    #[test]
    fn description_surfaces_sync_and_background_behavior() {
        let desc = tool().description.unwrap_or_default();
        assert!(
            desc.contains("blocks this turn"),
            "description must say the fork mode blocks (synchronous default)"
        );
        assert!(
            desc.contains("background"),
            "description must surface the background opt-in"
        );
    }

    #[test]
    fn require_inputs_gate_rejects_only_args_skill_without_inputs() {
        // Pins exec's gate: skill_takes_args && inputs_are_empty → missing_inputs_error.
        let err = require_inputs_conflict("relnotes", Some("[diff]"), "Process it", &Value::Null)
            .expect("args skill with null inputs must be rejected");
        assert!(err.contains("relnotes"));
        assert!(err.contains("requires inputs"));
        assert!(err.contains("[diff]"), "argument_hint must be surfaced");
        assert!(
            require_inputs_conflict("relnotes", Some("[diff]"), "Process it", &json!({})).is_some()
        );
        let ph = require_inputs_conflict("summarize", None, "Read $ARGUMENTS", &Value::Null)
            .expect("placeholder skill with no inputs must be rejected");
        assert!(!ph.contains("Expected arguments"));

        assert!(require_inputs_conflict("cleanup", None, "Just tidy up.", &Value::Null).is_none());
        assert!(require_inputs_conflict("cleanup", Some("  "), "Tidy.", &json!({})).is_none());

        assert!(require_inputs_conflict(
            "relnotes",
            Some("[diff]"),
            "Process $diff",
            &json!({"diff":"x"})
        )
        .is_none());
        // A bare-string $ARGUMENTS payload satisfies the gate.
        assert!(
            require_inputs_conflict("summarize", None, "Read $ARGUMENTS", &json!("the diff"))
                .is_none()
        );
    }

    #[test]
    fn require_inputs_gate_rejects_zero_match_keys() {
        // Pins exec's second gate: non-empty inputs matching no placeholder.
        let body = "Write $title with $content";
        let err = require_inputs_conflict(
            "write_memory",
            None,
            body,
            &json!({"target_file": "f", "instruction": "i"}),
        )
        .expect("zero-match inputs must be rejected");
        assert!(err.contains("$title, $content"));
        // One matching key is enough; extras are fine.
        assert!(require_inputs_conflict(
            "write_memory",
            None,
            body,
            &json!({"title": "t", "x": 1})
        )
        .is_none());
        // $ARGUMENTS bodies accept arbitrary keys.
        assert!(
            require_inputs_conflict("s", None, "Read $ARGUMENTS", &json!({"whatever": 1}))
                .is_none()
        );
    }

    #[test]
    fn background_rejected_only_with_inline() {
        // Fork modes accept background; inline rejects it (no fork to detach).
        assert!(background_mode_conflict("contextual", true).is_none());
        assert!(background_mode_conflict("isolated", true).is_none());
        assert!(background_mode_conflict("inline", true).is_some());
        // Default (background=false) is always fine, including inline.
        assert!(background_mode_conflict("inline", false).is_none());
        assert!(background_mode_conflict("contextual", false).is_none());
        assert!(background_mode_conflict("isolated", false).is_none());
    }
}
