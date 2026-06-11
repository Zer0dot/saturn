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
            "Ask the human user one or more questions. Questions are delivered asynchronously — \
             you will NOT get answers this turn. Continue with other work; answers arrive later \
             as CallbackResponse messages. Provide concise, well-thought-out options when the \
             answer is one of a known set of choices. Omit options for free-form questions.",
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

    let mut results = Vec::new();

    for q in questions {
        let Some(question) = q.get("question").and_then(|v| v.as_str()) else {
            return ToolResult::Error("Each question must have a 'question' string".into());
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

        // Create callback with to_agent=None (the user), optionally targeting a specific user
        let opts_ref: Option<&[String]> = if options.is_empty() {
            None
        } else {
            Some(&options)
        };
        let callback = match db::create_callback(
            ctx.pool,
            &crate::db::MessageSender::Agent(ctx.agent_id.to_string()),
            None,
            3600,
            target_user_id.as_deref(),
            Some(question),
            opts_ref,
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

        events::emit(
            ctx.events,
            SystemEvent::AgentAskUser {
                agent_id: ctx.agent_id.to_string(),
                agent_title: agent_title.clone(),
                callback_id: callback.id.clone(),
                question: question.to_string(),
                options: options.clone(),
                target_user: target_user_id.clone(),
                // Plain ask_user — no credential intent.
                purpose: None,
            },
        );

        info!(
            agent_id = %ctx.agent_id,
            callback_id = %callback.id,
            question = %question,
            "ask_user: question sent to user"
        );

        results.push(json!({
            "callback_id": callback.id,
            "question": question,
        }));
    }

    ToolResult::Success(json!({
        "status": "questions_sent",
        "questions": results,
        "note": "You will receive the user's answers as CallbackResponse messages. Continue with other work."
    }))
}
