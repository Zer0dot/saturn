//! ask_agent tool - ephemerally ask another agent a question.
//!
//! Forks the target into a one-turn ephemeral responder that inherits its
//! available active context into frozen owned history, answers with its turn output,
//! auto-terminates — history stays untouched; parallel asks run as concurrent,
//! non-serializing forks with a reduced toolset whose spawns cascade ephemeral.

use super::target_ref::{self, Resolved};
use super::{Args, ToolContext, ToolOut};
use crate::db::{self, MessageSender};
use crate::trigger_fork;
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("ask_agent")
        .with_description(
            "Ask another agent a question — N parallel calls fan out as N concurrent forks; \
             target's permanent history is untouched. Default tool for any read-only query \
             (knowledge lookups, status checks, \"what do you know about X?\"). Each call \
             forks the target with their current state, runs one turn, and its reply text \
             comes back to you; the fork then terminates. The target itself is never woken. \
             Use `send_message` only when the target must remember the exchange.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "target_agent": {
                    "type": "string",
                    "description": "Agent ID or unique 4+ char ID prefix; exact title as fallback. IDs match first. Must be a persistent (non-ephemeral) agent — forks are answer-only and not directly askable."
                },
                "question": {
                    "type": "string",
                    "description": "The question to ask. Include any context the target needs to answer; do not rely on whatever message they might have unanswered in their inbox."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of constrained answers the fork should pick from. Omit for free-form questions. Reduces fork generation cost and gives you a structured-answer affordance."
                },
                "expected_wait_secs": {
                    "type": "integer",
                    "description": "Estimated time in seconds for the fork to respond. Used for callback ping timing. Defaults to the global callback_ping_interval."
                }
            },
            "required": ["target_agent", "question"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let target_name = args.opt_str("target_agent").ok_or(
        "Missing 'target_agent' (ID, 4+ char ID prefix, or exact title of the agent to ask)",
    )?;
    let question = args.req_str("question")?;
    if question.trim().is_empty() {
        return Err("Question must not be empty".into());
    }
    let options = args.str_list("options");

    let target = match target_ref::resolve_agent(ctx.pool, target_name).await {
        Ok(Resolved::Found(t)) => t,
        Ok(Resolved::NotFound) => {
            return Err(format!(
                "No active agent matches '{}' (full ID, unique 4+ char ID prefix, or exact title).{} \
                 Use `search_agents` to find IDs.",
                target_name,
                target_ref::not_found_hint(target_name)
            )
            .into());
        }
        Ok(Resolved::Ambiguous(msg)) => return Err(msg.into()),
        Err(e) => return Err(format!("DB error looking up target: {}", e).into()),
    };

    if target.id == ctx.agent_id {
        return Err(
            "Cannot ask yourself — `ask_agent` is for cross-agent queries. \
             If you're trying to think through something, just do it inline."
                .into(),
        );
    }
    if target.status == db::AgentStatus::Terminated {
        return Err(
            format!("Target agent '{target_name}' is terminated and cannot be asked").into(),
        );
    }
    // Forks are answer-only — ask-a-fork would make ownership chains ambiguous.
    if target.ephemeral_parent_id.is_some() {
        return Err(format!(
            "Target agent '{}' is itself an ephemeral fork — forks are answer-only. \
             Ask their parent ({:?}) instead, or ask a different persistent agent.",
            target_name, target.ephemeral_parent_id
        )
        .into());
    }

    let snapshot = crate::ask_snapshot::capture(ctx.interrupt_map, &target.id);
    let floor = ctx.config.callback_ping_interval_secs;
    let expected_wait = args
        .opt_u64("expected_wait_secs")
        .unwrap_or(floor)
        .max(floor);
    let asker = MessageSender::Agent(ctx.agent_id.to_string());
    let round = db::create_initial_ask(
        ctx.pool,
        &target,
        &asker,
        question,
        &options,
        expected_wait,
        snapshot.as_deref(),
    )
    .await
    .map_err(|error| format!("Could not create Ask: {error}"))?;
    trigger_fork::emit_question_round(ctx.events, &round, &target.id, &asker, question, &options);
    info!(agent_id = %ctx.agent_id, target_id = %target.id, fork_id = %round.fork.id, "Ask side exchange created");
    Ok(json!({
        "status": "asked", "fork_id": round.fork.id, "callback_id": round.callback.id,
        "exchange_id": round.exchange_id,
        "note": "A read-only snapshot fork will answer via CallbackResponse. The target is not interrupted or changed; this execution terminates after answering."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    #[tokio::test]
    async fn unanswerable_targets_and_blank_questions_are_refused() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let gone = agent(&pool, "Gone").await;
        assert!(db::force_terminate_agent(&pool, &gone.id).await.unwrap());
        let fork = db::create_ephemeral_agent(
            &pool, "Fork", None, None, None, None, None, None, &caller.id, None,
        )
        .await
        .unwrap();
        let rig = Rig::new(&pool);
        for (target, question, expected) in [
            (&caller.id, "q", "Cannot ask yourself"),
            (&caller.id, " ", "Question must not be empty"),
            (&gone.id, "q", "is terminated and cannot be asked"),
            (&fork.id, "q", "is itself an ephemeral fork"),
        ] {
            let args = json!({"target_agent": target, "question": question});
            let refused = rig.run(&caller.id, "ask_agent", &args).await.unwrap_err();
            assert!(refused.0.contains(expected), "{}", refused.0);
        }
    }

    /// Pins description framing (parallelism + zero-target-history) so edits
    /// don't erode routing vs `send_message`.
    #[test]
    fn description_leads_with_parallelism_and_history_untouched() {
        let desc = tool().description.unwrap_or_default();
        assert!(
            desc.contains("parallel"),
            "ask_agent description must surface the parallelism value prop"
        );
        assert!(
            desc.contains("history is untouched"),
            "ask_agent description must surface zero-target-history value prop"
        );
        assert!(
            desc.contains("read-only"),
            "ask_agent description must name the read-only query case"
        );
    }
}
