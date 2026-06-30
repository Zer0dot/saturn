//! ask_user tool - ask the human user a question asynchronously.

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("ask_user")
        .with_description(
            "Ask the human user one or more questions. The DEFAULT way to interview the user, run \
             a quiz, or gather their opinions/preferences — use it instead of guessing or asking \
             in prose. Multiple questions in ONE call are batched: the user answers them all at \
             once and you get a SINGLE CallbackResponse pairing each question to its answer. \
             Delivered asynchronously — answers arrive later as a CallbackResponse, not this \
             turn; continue other work. When the answer is one of a known set, ALWAYS pass \
             `options`, each label a concise real answer (e.g. \"Dark mode\", \"Under $50/mo\") — \
             NEVER lettered/numbered placeholders like \"A\"/\"Option 1\". Omit `options` only for \
             free-form questions.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {
                                "type": "string",
                                "description": "The question to ask the user"
                            },
                            "options": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional list of choices. Omit for free-form questions."
                            }
                        },
                        "required": ["question"]
                    },
                    "description": "One or more questions to ask the user"
                },
                "target_user": {
                    "type": "string",
                    "description": "Optional. The name or ID of a specific user who must answer. If omitted, any user can answer. User names appear in the From header of messages from human users (e.g. 'From: Alice (human user)')."
                }
            },
            "required": ["questions"]
        }))
}

/// Parse the `questions` array into `SubQuestion`s. Pure so the
/// one-call-however-many-questions → one-batch contract is unit-testable
/// without a `ToolContext`. Errors on a malformed entry (missing `question`).
fn parse_sub_questions(questions: &[Value]) -> Result<Vec<crate::db::SubQuestion>, String> {
    let mut subs = Vec::with_capacity(questions.len());
    for q in questions {
        let Some(question) = q.get("question").and_then(|v| v.as_str()) else {
            return Err("Each question must have a 'question' string".into());
        };
        let options: Vec<String> = q
            .get("options")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        subs.push(crate::db::SubQuestion {
            question: question.to_string(),
            options,
        });
    }
    Ok(subs)
}

/// Split a parsed question set into the callback's storage columns. A single
/// question populates the scalar `question`/`options` (and `sub_questions`
/// stays `None`) so existing single-ask surfaces are byte-identical; 2+
/// questions go in `sub_questions` and the scalars stay `None`. Empty input is
/// an unreachable caller-guarded state — returns all-`None`.
#[allow(clippy::type_complexity)]
fn batch_scalar_split(
    subs: &[crate::db::SubQuestion],
) -> (
    Option<&str>,
    Option<&[String]>,
    Option<&[crate::db::SubQuestion]>,
) {
    if subs.len() > 1 {
        return (None, None, Some(subs));
    }
    let Some(first) = subs.first() else {
        return (None, None, None);
    };
    let opts: Option<&[String]> = if first.options.is_empty() {
        None
    } else {
        Some(first.options.as_slice())
    };
    (Some(first.question.as_str()), opts, None)
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(questions) = args.get("questions").and_then(|v| v.as_array()) else {
        return ToolResult::Error("Missing 'questions' array".into());
    };

    if questions.is_empty() {
        return ToolResult::Error("'questions' array must not be empty".into());
    }

    // Optional: target a specific user by name or ID. Resolve to user_id.
    let target_user_id = if let Some(target) = args.get("target_user").and_then(|v| v.as_str()) {
        // Try by ID first, then by display name (agents typically know names, not IDs)
        let user = match db::get_user(ctx.pool, target).await {
            Ok(Some(u)) => Some(u),
            Ok(None) => match db::get_user_by_name(ctx.pool, target).await {
                Ok(u) => u,
                Err(e) => return ToolResult::Error(format!("Failed to look up user: {}", e)),
            },
            Err(e) => return ToolResult::Error(format!("Failed to look up user: {}", e)),
        };
        match user {
            Some(u) => Some(u.id),
            None => {
                return ToolResult::Error(format!(
                    "target_user '{}' does not match any known user (by name or ID)",
                    target
                ));
            }
        }
    } else {
        None
    };

    // Look up agent title for SSE event display
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    // Parse every question up front into the batched SubQuestion shape. One
    // ask_user call — however many questions — becomes ONE callback the user
    // answers all at once, returning ONE combined CallbackResponse pairing each
    // question to its answer.
    let subs = match parse_sub_questions(questions) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(e),
    };

    // Single-question asks keep the scalar `question`/`options` columns
    // populated (and `sub_questions` NULL) so existing single-ask rendering,
    // framing, and asked-questions surfaces are byte-identical to before.
    // Multi-question batches carry `sub_questions` and leave the scalars NULL.
    let is_batch = subs.len() > 1;
    let (scalar_question, scalar_options, sub_ref) = batch_scalar_split(&subs);

    let callback = match db::create_callback(
        ctx.pool,
        &crate::db::MessageSender::Agent(ctx.agent_id.to_string()),
        None,
        3600,
        target_user_id.as_deref(),
        scalar_question,
        scalar_options,
        sub_ref,
        None,
        None,
    )
    .await
    {
        Ok(cb) => cb,
        Err(e) => return ToolResult::Error(format!("Failed to create callback: {}", e)),
    };

    events::emit(
        ctx.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: ctx.agent_id.to_string(),
            to: "user".to_string(),
        },
    );

    // SSE: ONE AgentAskUser per ask_user call. For a single question the scalar
    // `question`/`options` carry it (and `sub_questions` is empty) so existing
    // single-ask UI is unchanged; a batch sets `sub_questions` to the full list.
    let (event_question, event_options) = if is_batch {
        (String::new(), Vec::new())
    } else {
        (subs[0].question.clone(), subs[0].options.clone())
    };
    events::emit(
        ctx.events,
        SystemEvent::AgentAskUser {
            agent_id: ctx.agent_id.to_string(),
            agent_title: agent_title.clone(),
            callback_id: callback.id.clone(),
            question: event_question,
            options: event_options,
            sub_questions: if is_batch { subs.clone() } else { Vec::new() },
            target_user: target_user_id.clone(),
            // Plain ask_user — no credential intent.
            purpose: None,
        },
    );

    info!(
        agent_id = %ctx.agent_id,
        callback_id = %callback.id,
        question_count = subs.len(),
        "ask_user: question(s) sent to user"
    );

    ToolResult::Success(json!({
        "status": "questions_sent",
        "callback_id": callback.id,
        "question_count": subs.len(),
        "note": "Your question(s) were sent to the user as ONE batched callback. You will receive the user's answer(s) as a single CallbackResponse message pairing each question to its answer. Continue with other work."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_sub_questions_collects_question_and_options() {
        let qs = vec![
            json!({ "question": "Color?", "options": ["red", "blue"] }),
            json!({ "question": "Free?" }),
        ];
        let subs = parse_sub_questions(&qs).unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].question, "Color?");
        assert_eq!(subs[0].options, vec!["red".to_string(), "blue".to_string()]);
        assert_eq!(subs[1].question, "Free?");
        assert!(subs[1].options.is_empty());
    }

    #[test]
    fn parse_sub_questions_errors_on_missing_question() {
        let qs = vec![json!({ "options": ["a"] })];
        assert!(parse_sub_questions(&qs).is_err());
    }

    #[test]
    fn batch_scalar_split_single_question_uses_scalars() {
        let subs = vec![crate::db::SubQuestion {
            question: "Q?".into(),
            options: vec!["a".into()],
        }];
        let (q, opts, sub) = batch_scalar_split(&subs);
        assert_eq!(q, Some("Q?"));
        assert_eq!(opts, Some(["a".to_string()].as_slice()));
        // A single ask never carries sub_questions — keeps storage byte-identical.
        assert!(sub.is_none());
    }

    #[test]
    fn batch_scalar_split_single_free_form_omits_options() {
        let subs = vec![crate::db::SubQuestion {
            question: "Q?".into(),
            options: vec![],
        }];
        let (q, opts, sub) = batch_scalar_split(&subs);
        assert_eq!(q, Some("Q?"));
        assert!(opts.is_none());
        assert!(sub.is_none());
    }

    #[test]
    fn batch_scalar_split_multi_question_uses_sub_questions() {
        // Two questions in one call → ONE batch (sub_questions set, scalars NULL).
        let subs = vec![
            crate::db::SubQuestion {
                question: "Q1?".into(),
                options: vec!["a".into()],
            },
            crate::db::SubQuestion {
                question: "Q2?".into(),
                options: vec![],
            },
        ];
        let (q, opts, sub) = batch_scalar_split(&subs);
        assert!(q.is_none());
        assert!(opts.is_none());
        assert_eq!(sub.map(|s| s.len()), Some(2));
        // Per-question options survive into the batch.
        let sub = sub.unwrap();
        assert_eq!(sub[0].options, vec!["a".to_string()]);
        assert!(sub[1].options.is_empty());
    }
}
