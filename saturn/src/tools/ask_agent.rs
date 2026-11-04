//! ask_agent tool - ephemerally ask another agent a question.
//!
//! Forks the target into a one-turn ephemeral responder that inherits its
//! available active context into frozen owned history, answers with its turn output,
//! auto-terminates — history stays untouched; parallel asks run as concurrent,
//! non-serializing forks with a reduced toolset whose spawns cascade ephemeral.

use super::{ToolContext, ToolResult};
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
                    "description": "Agent ID or exact title (as shown by `search_agents`); IDs match first. Must be a persistent (non-ephemeral) agent — forks are answer-only and not directly askable."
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(target_name) = args.get("target_agent").and_then(|v| v.as_str()) else {
        return ToolResult::Error(
            "Missing 'target_agent' (ID or exact title of the agent to ask)".into(),
        );
    };
    let Some(question) = args.get("question").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'question'".into());
    };

    if question.trim().is_empty() {
        return ToolResult::Error("Question must not be empty".into());
    }

    let options: Vec<String> = args
        .get("options")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let target = match resolve_target(ctx.pool, target_name).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return ToolResult::Error(format!(
                "No active agent with ID or title '{}'. Use `search_agents` to see who's available.",
                target_name
            ));
        }
        Err(e) => return ToolResult::Error(format!("DB error looking up target: {}", e)),
    };

    if target.id == ctx.agent_id {
        return ToolResult::Error(
            "Cannot ask yourself — `ask_agent` is for cross-agent queries. \
             If you're trying to think through something, just do it inline."
                .into(),
        );
    }

    if target.status == db::AgentStatus::Terminated {
        return ToolResult::Error(format!(
            "Target agent '{}' is terminated and cannot be asked",
            target_name
        ));
    }

    // Forks are answer-only — ask-a-fork would make ownership chains ambiguous.
    if target.ephemeral_parent_id.is_some() {
        return ToolResult::Error(format!(
            "Target agent '{}' is itself an ephemeral fork — forks are answer-only. \
             Ask their parent ({:?}) instead, or ask a different persistent agent.",
            target_name, target.ephemeral_parent_id
        ));
    }

    let snapshot = crate::ask_snapshot::capture(ctx.interrupt_map, &target.id);

    let expected_wait = args
        .get("expected_wait_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(ctx.config.callback_ping_interval_secs)
        .max(ctx.config.callback_ping_interval_secs);
    let asker = MessageSender::Agent(ctx.agent_id.to_string());
    let round = match db::create_initial_ask(
        ctx.pool,
        &target,
        &asker,
        question,
        &options,
        expected_wait,
        snapshot.as_deref(),
    )
    .await
    {
        Ok(round) => round,
        Err(error) => return ToolResult::Error(format!("Could not create Ask: {error}")),
    };
    trigger_fork::emit_question_round(ctx.events, &round, &target.id, &asker, question, &options);
    info!(agent_id = %ctx.agent_id, target_id = %target.id, fork_id = %round.fork.id, "Ask side exchange created");
    ToolResult::Success(json!({
        "status": "asked", "fork_id": round.fork.id, "callback_id": round.callback.id,
        "exchange_id": round.exchange_id,
        "note": "A read-only snapshot fork will answer via CallbackResponse. The target is not interrupted or changed; this execution terminates after answering."
    }))
}

/// IDs match first, then exact title (unique among active persistent agents).
/// An ID hit is returned whatever its status so `exec` can explain why a
/// terminated agent or fork can't be asked.
async fn resolve_target(
    pool: &sqlx::SqlitePool,
    target: &str,
) -> Result<Option<db::Agent>, sqlx::Error> {
    match db::get_agent(pool, target).await? {
        Some(agent) => Ok(Some(agent)),
        None => db::get_agent_by_title(pool, target).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn target_resolution_accepts_ids_and_exact_titles() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .expect("in-memory database");
        db::run_migrations(&pool).await.expect("migrations");
        let target = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
            .await
            .expect("target");

        for target_ref in [target.id.as_str(), target.title.as_str()] {
            let resolved = resolve_target(&pool, target_ref)
                .await
                .expect("target lookup")
                .expect("target must resolve");
            assert_eq!(resolved.id, target.id);
        }
        assert!(resolve_target(&pool, "unknown")
            .await
            .expect("unknown lookup")
            .is_none());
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
