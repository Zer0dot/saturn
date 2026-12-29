//! ask_user tool - ask the human user a question asynchronously.

use super::target_ref::{self, Resolved};
use super::{Args, ToolContext, ToolOut};
use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("ask_user")
        .with_description(
            "Ask the human user one or more questions: to interview them, run a quiz, gather \
             preferences, or settle a choice that changes what you build and that you cannot find \
             yourself. For unspecified details, choose sensibly and say so. Never ask in prose. Multiple questions in ONE call are batched: the user answers them all at \
             once and you get a SINGLE CallbackResponse pairing each question to its answer. \
             Delivered asynchronously — answers arrive later as a CallbackResponse, not this \
             turn; continue other work. When the answer is one of a known set, ALWAYS pass \
             `options`, each label a concise real answer (e.g. \"Dark mode\", \"Under $50/mo\") — \
             NEVER lettered/numbered placeholders like \"A\"/\"Option 1\". Omit `options` only for \
             free-form questions. The user can always type a custom answer instead of picking \
             an option.",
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
                    "description": "Optional. User who must answer: user ID or unique 4+ char ID prefix (`user_id` from `get_timezone`); exact name (e.g. 'Alice' from 'From: Alice (human user)') as fallback. If omitted, any user can answer."
                }
            },
            "required": ["questions"]
        }))
}

/// `questions` as an array, tolerating a JSON-encoded-string array (some
/// models double-encode); other shapes get a corrective, type-naming error.
fn parse_questions(args: &Value) -> Result<Vec<Value>, String> {
    let Some(v) = args.get("questions") else {
        return Err("Missing 'questions' array".into());
    };
    let corrective = |got: &str| {
        format!(
            "'questions' must be a literal JSON array of {{question, options}} objects — \
             it arrived as {got}. Do not JSON-encode the array."
        )
    };
    match v {
        Value::Array(a) => Ok(a.clone()),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => Ok(a),
            _ => Err(corrective("a string")),
        },
        Value::Object(_) => Err(corrective("an object")),
        Value::Null => Err(corrective("null")),
        Value::Bool(_) => Err(corrective("a boolean")),
        Value::Number(_) => Err(corrective("a number")),
    }
}

fn parse_sub_questions(questions: &[Value]) -> Result<Vec<db::SubQuestion>, String> {
    let mut subs = Vec::with_capacity(questions.len());
    for q in questions {
        let Some(question) = q.opt_str("question") else {
            return Err("Each question must have a 'question' string".into());
        };
        subs.push(db::SubQuestion {
            question: question.to_string(),
            options: q.str_list("options"),
        });
    }
    Ok(subs)
}

/// Splits into callback storage: 1 question -> scalars; 2+ -> sub_questions.
#[allow(clippy::type_complexity)]
fn batch_scalar_split(
    subs: &[db::SubQuestion],
) -> (Option<&str>, Option<&[String]>, Option<&[db::SubQuestion]>) {
    match subs {
        [] => (None, None, None),
        [one] => {
            let options = (!one.options.is_empty()).then_some(one.options.as_slice());
            (Some(one.question.as_str()), options, None)
        }
        _ => (None, None, Some(subs)),
    }
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let questions = parse_questions(args)?;
    if questions.is_empty() {
        return Err("'questions' array must not be empty".into());
    }

    let target_user_id = if let Some(target) = args.opt_str("target_user") {
        match target_ref::resolve_user(ctx.pool, target).await {
            Ok(Resolved::Found(u)) => Some(u.id),
            Ok(Resolved::NotFound) => {
                return Err(format!(
                    "target_user '{}' matches no user (full ID, unique 4+ char ID prefix, or exact name).{}",
                    target,
                    target_ref::user_not_found_hint(target)
                )
                .into());
            }
            Ok(Resolved::Ambiguous(msg)) => return Err(msg.into()),
            Err(e) => return Err(format!("Failed to look up user: {}", e).into()),
        }
    } else {
        None
    };

    let agent_title = ctx.agent_title().await;

    // One call, N questions → one callback, one combined CallbackResponse.
    let subs = parse_sub_questions(&questions)?;
    let (question, options, sub_questions) = batch_scalar_split(&subs);
    let callback = db::create_callback(
        ctx.pool,
        db::NewCallback {
            target_user: target_user_id.as_deref(),
            question,
            options,
            sub_questions,
            ..db::NewCallback::new(
                &db::MessageSender::Agent(ctx.agent_id.to_string()),
                None,
                3600,
            )
        },
    )
    .await
    .map_err(|e| format!("Failed to create callback: {}", e))?;

    events::emit(ctx.events, SystemEvent::callback_created(&callback));
    events::emit(
        ctx.events,
        SystemEvent::ask_user(ctx.agent_id, agent_title, &callback),
    );
    info!(
        agent_id = %ctx.agent_id,
        callback_id = %callback.id,
        question_count = subs.len(),
        "ask_user: question(s) sent to user"
    );
    Ok(json!({
        "status": "questions_sent",
        "callback_id": callback.id,
        "question_count": subs.len(),
        "note": "Your question(s) were sent to the user as ONE batched callback. You will receive the user's answer(s) as a single CallbackResponse message pairing each question to its answer. Continue with other work."
    }))
}

impl ToolContext<'_> {
    /// The caller's title for a question the user reads; its id when unknown.
    pub(super) async fn agent_title(&self) -> String {
        match db::get_agent(self.pool, self.agent_id).await {
            Ok(Some(agent)) => agent.title,
            _ => self.agent_id.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_description_warns_agents_about_off_menu_answers() {
        // The UI always offers an "Other" free-text escape on option questions;
        // the description must prime agents to accept answers outside `options`.
        let desc = tool().description.unwrap_or_default();
        assert!(desc.contains("custom answer"), "{desc}");
    }

    #[tokio::test]
    async fn an_unknown_target_is_pointed_to_the_id_that_a_rename_keeps() {
        let f = crate::tools::dispatch::fixture::Fixture::new().await;
        let user = db::create_user(&f.pool, "Alice").await.unwrap();
        db::set_user_display_name(&f.pool, &user.id, "Ada")
            .await
            .unwrap();
        let ask = |target: &str| {
            let ask = json!({"questions": [{"question": "Which?"}], "target_user": target});
            f.run("agent", "ask_user", ask)
        };
        let error = format!("{:?}", ask("Alice").await.unwrap_err());
        assert!(error.contains("matches no user"), "{error}");
        assert!(error.contains("(human user:<ID>)"), "{error}");
        ask(db::short_user_id(&user.id)).await.unwrap();
    }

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
        assert!(parse_sub_questions(&[json!({ "options": ["a"] })]).is_err());
    }

    #[test]
    fn batch_scalar_split_uses_scalars_for_one_question_only() {
        let sub = |q: &str, opts: &[&str]| db::SubQuestion {
            question: q.into(),
            options: opts.iter().map(|o| o.to_string()).collect(),
        };
        let single = [sub("Q?", &["a"])];
        let a = ["a".to_string()];
        // A single ask never carries sub_questions — keeps storage byte-identical.
        assert_eq!(
            batch_scalar_split(&single),
            (Some("Q?"), Some(&a[..]), None)
        );
        let free = [sub("Q?", &[])];
        assert_eq!(batch_scalar_split(&free), (Some("Q?"), None, None));
        // Two questions in one call → ONE batch (sub_questions set, scalars NULL).
        let batch = [sub("Q1?", &["a"]), sub("Q2?", &[])];
        let (q, opts, subs) = batch_scalar_split(&batch);
        assert_eq!((q, opts), (None, None));
        let subs = subs.unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].options, a);
        assert!(subs[1].options.is_empty());
    }

    #[test]
    fn parse_questions_accepts_arrays_and_corrects_other_shapes() {
        let qs = parse_questions(&json!({"questions": [{"question": "Which?"}]})).unwrap();
        assert_eq!(qs.len(), 1);
        // The model double-encoded the array.
        let args = json!({"questions": "[{\"question\": \"Which?\", \"options\": [\"a\"]}]"});
        assert_eq!(parse_questions(&args).unwrap()[0]["question"], "Which?");
        assert_eq!(
            parse_questions(&json!({})).unwrap_err(),
            "Missing 'questions' array"
        );
        // The corrective text must name what arrived; a bare "missing" looped.
        for (questions, got) in [
            (json!("not json"), "arrived as a string"),
            (json!(7), "arrived as a number"),
            (json!({"question": "x"}), "arrived as an object"),
        ] {
            let err = parse_questions(&json!({ "questions": questions })).unwrap_err();
            assert!(err.contains(got), "{err}");
            assert!(err.contains("Do not JSON-encode"), "{err}");
        }
    }
}
