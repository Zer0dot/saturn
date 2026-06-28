//! use_skill tool — invoke a procedural skill.
//!
//! Three modes:
//! - **contextual (default)**: fork the caller into a one-turn agent that
//!   inherits the caller's history up to now, seed it with the rendered skill
//!   procedure, and have it return its result to the caller via a spawn
//!   callback. The fork's intermediate work never touches the caller's
//!   history — only the final result arrives, as a CallbackResponse. Mirrors
//!   `ask_agent`'s fork + callback machinery, seeded with the skill body.
//! - **isolated**: same fork + callback machinery, but the fork inherits NONE
//!   of the caller's history (`snapshot = None`) — a clean room for
//!   self-contained skills.
//! - **inline**: return the rendered procedure as the tool result so the
//!   caller executes it inline in its own context this turn.
//!
//! Skills route exclusively through this tool — they are never first-class
//! tools, so there's no tool-name collision surface. `use_skill` is on the
//! ephemeral deny-list: a skill-execution fork can't invoke another skill
//! (no fork-of-fork), mirroring `ask_agent`'s ephemeral-target rejection.

use super::{ToolContext, ToolResult};
use crate::db::{self, MessageSender};
use crate::events::{self, SystemEvent};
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
                    "description": "Inputs object. Each key `k` substitutes the skill's `$k` placeholder; the whole object substitutes `$ARGUMENTS`. REQUIRED when the skill takes arguments (it declares an argument_hint or its body references `$` placeholders) — invoking such a skill with no inputs is rejected. Optional (and can be omitted) for skills that take no arguments. Check the skill's argument_hint via `read_skill`/`browse_skills`."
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

/// The require-inputs gate, applied only when the skill actually takes
/// arguments (non-empty `argument_hint` OR `$`-placeholders in the body): empty
/// inputs (absent/null/`{}`) → reject, surfacing `argument_hint`; any non-empty
/// inputs are accepted. Argless skills stay invocable with no inputs. Returns
/// the actionable error when rejected, `None` when the invocation may proceed.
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
        return Some(invoke::missing_inputs_error(skill_name, argument_hint));
    }
    None
}

/// `background: true` only makes sense for fork modes — `inline` runs in the
/// caller's own turn and has no fork to detach. Returns the rejection message
/// when the combination is invalid, `None` otherwise.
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

/// Resolve the requested `mode`, defaulting to "contextual" — a fork that
/// inherits the caller's history (the same mechanism `ask_agent` uses).
/// "isolated" is a bare fork that inherits none of it; "inline" runs the
/// procedure in the caller's own turn (no fork). Unknown values are rejected.
/// Returns the resolved mode or an actionable error string.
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

    // Resolve the skill via the DB index, then read its body from disk.
    let skill = match db::get_skill(ctx.pool, name).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return ToolResult::Error(format!(
                "No skill named '{}'. Use `browse_skills` to see what's available.",
                name
            ));
        }
        Err(e) => return ToolResult::Error(format!("DB error looking up skill: {}", e)),
    };

    if skill.disable_model_invocation {
        return ToolResult::Error(format!(
            "Skill '{}' is marked user-invocation-only (disable-model-invocation) and can't be \
             invoked by an agent.",
            name
        ));
    }

    let root = Path::new(&ctx.skills.dir);
    let raw = match skills::storage::read_skill_md(root, name) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to read skill '{}': {}", name, e)),
    };
    let parsed = match skills::parser::parse_skill_md(&raw) {
        Ok(p) => p,
        Err(e) => return ToolResult::Error(format!("Skill '{}' is malformed: {}", name, e)),
    };

    // Require inputs when the skill actually takes arguments and the caller
    // supplied none. Argless skills stay invocable with no inputs.
    if let Some(err) =
        require_inputs_conflict(name, skill.argument_hint.as_deref(), &parsed.body, &inputs)
    {
        return ToolResult::Error(err);
    }

    let rendered = invoke::render_body(&parsed.body, &inputs);
    let allowed = invoke::allowed_tools(&parsed.frontmatter);

    if mode == "inline" {
        // Inline mode: hand the procedure back as the tool result so the
        // caller executes it inline THIS turn. (A separate history row would
        // only be visible next turn.)
        events::emit(
            ctx.events,
            SystemEvent::SkillInvoked {
                caller_id: ctx.agent_id.to_string(),
                skill_name: name.to_string(),
                ephemeral: false,
                fork_id: None,
            },
        );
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
            "note": "Execute the procedure above inline in your current turn."
        }));
    }

    // Fork modes (isolated | contextual): fork-and-callback.
    let caller = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a,
        Ok(None) => return ToolResult::Error("Calling agent not found.".into()),
        Err(e) => return ToolResult::Error(format!("DB error loading caller: {}", e)),
    };

    // Model resolution: skill `effort` → tier → resolved model; else inherit
    // the caller's model (mirrors ask_agent inheriting the target's model).
    let model: Option<String> = match invoke::effort_to_tier(skill.effort.as_deref()) {
        Some(tier) => match ctx.resolved_tiers.resolve(Some(tier)) {
            Ok(m) => Some(m),
            Err(_) => caller.model.clone(),
        },
        None => caller.model.clone(),
    };

    // Snapshot bound decides whether the fork inherits the caller's history:
    //   isolated   → None (zero inherited rows; the inherited-rows branch in
    //                get_history_messages is skipped entirely)
    //   contextual → caller's latest history rowid (fork sees the caller's
    //                history up to now, then its seeded skill body — same
    //                mechanism ask_agent uses to inherit a target's context).
    //                `None` (caller has no history yet) yields zero inherited rows.
    let snapshot = if mode == "contextual" {
        match db::get_latest_history_rowid(ctx.pool, ctx.agent_id).await {
            Ok(r) => r,
            Err(e) => return ToolResult::Error(format!("Failed to read caller snapshot: {}", e)),
        }
    } else {
        None
    };

    // Spawn + seed + wire the fork through the shared helper (same path the
    // user-invocation REST endpoint uses). asker = the calling agent → the
    // result returns as a CallbackResponse in this agent's inbox.
    let params = SkillForkParams {
        skill_name: name,
        rendered_body: &rendered,
        allowed_tools: &allowed,
        asker: MessageSender::Agent(ctx.agent_id.to_string()),
        caller_label: ctx.agent_id.to_string(),
        parent_agent_id: ctx.agent_id,
        snapshot,
        model: model.as_deref(),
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

            // Synchronous (default): park this turn and block until the fork's
            // spawn callback resolves, then return the result inline. Parking
            // frees a dispatch slot for the fork (so this caller's executing
            // slot doesn't starve it) and tells send_message to suppress the
            // redundant inbox delivery for this specific callback. The
            // executor's interrupt select! wraps this await, so an operator
            // stop / priority interrupt cancels the block (the guard drops and
            // un-parks); the fork then finishes and auto-terminates on its own.
            let timeout = Duration::from_secs(ctx.skills.sync_timeout_secs);
            let poll = Duration::from_millis(ctx.skills.sync_poll_interval_ms);
            info!(
                agent_id = %ctx.agent_id,
                fork_id = %fork.id,
                callback_id = %callback.id,
                skill = %name,
                %mode,
                timeout_secs = ctx.skills.sync_timeout_secs,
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
                    ToolResult::Success(json!({
                        "status": "completed",
                        "mode": mode,
                        "skill": name,
                        "result": payload,
                    }))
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
                        timeout_secs = ctx.skills.sync_timeout_secs,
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
                        name, ctx.skills.sync_timeout_secs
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
            // Fork was created but a setup step failed — terminate it so we
            // don't leave an immortal orphan with partial state.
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

#[cfg(test)]
mod tests {
    use super::*;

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
        // All three modes are selectable.
        assert_eq!(
            resolve_mode(&json!({"mode": "contextual"})).unwrap(),
            "contextual"
        );
        assert_eq!(
            resolve_mode(&json!({"mode": "isolated"})).unwrap(),
            "isolated"
        );
        assert_eq!(resolve_mode(&json!({"mode": "inline"})).unwrap(), "inline");
        // Unknown values are rejected.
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
        // This is the exact gate `exec` runs (lines under the skill-load): it
        // wires `skill_takes_args && inputs_are_empty` and surfaces
        // `missing_inputs_error`. Flipping the conjunction, dropping a clause,
        // or not passing `argument_hint` through would change these outcomes.

        // args-taking skill (hint) + no inputs → rejected, hint surfaced.
        let err = require_inputs_conflict("relnotes", Some("[diff]"), "Process it", &Value::Null)
            .expect("args skill with null inputs must be rejected");
        assert!(err.contains("relnotes"));
        assert!(err.contains("requires inputs"));
        assert!(err.contains("[diff]"), "argument_hint must be surfaced");
        // Empty object is also "no inputs".
        assert!(
            require_inputs_conflict("relnotes", Some("[diff]"), "Process it", &json!({})).is_some()
        );
        // Placeholder-only skill (no hint) + no inputs → rejected, no dangling clause.
        let ph = require_inputs_conflict("summarize", None, "Read $ARGUMENTS", &Value::Null)
            .expect("placeholder skill with no inputs must be rejected");
        assert!(!ph.contains("Expected arguments"));

        // Argless skill (no hint, no placeholders) + no inputs → allowed.
        assert!(require_inputs_conflict("cleanup", None, "Just tidy up.", &Value::Null).is_none());
        assert!(require_inputs_conflict("cleanup", Some("  "), "Tidy.", &json!({})).is_none());

        // args-taking skill WITH inputs → allowed.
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
