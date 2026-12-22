//! Integration coverage for `ask_user`'s `exec()` glue: persisted callback
//! columns + `AgentAskUser` SSE event shape, for the scalar and batch paths.

use crate::common::{callback_row, create_test_agent, drain, test_pool, ToolResultExt, ToolRig};
use saturn::events::SystemEvent;
use saturn::tools::ToolResult;
use serde_json::{json, Value};

/// Runs `ask_user` through the real dispatch router as a fresh agent;
/// returns the outcome, the events it emitted and the pool.
async fn ask_user(args: Value) -> (ToolResult, Vec<SystemEvent>, sqlx::SqlitePool) {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let rig = ToolRig::new(&pool);
    let mut events = rig.events.subscribe();
    let result = rig.run(&agent.id, "ask_user", args).await;
    (result, drain(&mut events), pool)
}

/// The `AgentAskUser` event's callback id, question, options and sub-questions.
fn ask_event(events: &[SystemEvent]) -> (&str, &str, &[String], Vec<&str>) {
    let event = events.iter().find_map(|e| match e {
        SystemEvent::AgentAskUser {
            callback_id,
            question,
            options,
            sub_questions,
            ..
        } => Some((
            callback_id.as_str(),
            question.as_str(),
            options.as_slice(),
            sub_questions.iter().map(|q| q.question.as_str()).collect(),
        )),
        _ => None,
    });
    event.expect("ask_user must emit an AgentAskUser event")
}

#[tokio::test]
async fn exec_single_question_writes_scalar_callback_and_event() {
    let args = json!({
        "questions": [{ "question": "Pick a color", "options": ["red", "blue"] }]
    });
    let (result, events, pool) = ask_user(args).await;
    let callback_id = result.ok()["callback_id"].as_str().unwrap().to_string();

    let cb = callback_row(&pool, &callback_id).await;
    let colors = vec!["red".to_string(), "blue".to_string()];
    assert_eq!(cb.question.as_deref(), Some("Pick a color"));
    assert_eq!(cb.options.as_ref(), Some(&colors));
    assert!(
        cb.sub_questions.is_none(),
        "single ask must not populate sub_questions"
    );

    let (event_cb, question, options, subs) = ask_event(&events);
    assert_eq!(event_cb, callback_id);
    assert_eq!(question, "Pick a color");
    assert_eq!(options, colors.as_slice());
    assert!(
        subs.is_empty(),
        "single ask event must not carry sub_questions"
    );
}

#[tokio::test]
async fn exec_multi_question_writes_batch_callback_and_event() {
    let args = json!({
        "questions": [
            { "question": "Color?", "options": ["red", "blue"] },
            { "question": "Why?" }
        ]
    });
    let (result, events, pool) = ask_user(args).await;
    let value = result.ok();
    assert_eq!(
        value["question_count"].as_u64(),
        Some(2),
        "one callback, two questions"
    );
    let callback_id = value["callback_id"].as_str().unwrap();

    let cb = callback_row(&pool, callback_id).await;
    assert!(
        cb.question.is_none() && cb.options.is_none(),
        "batch must leave scalar question/options NULL"
    );
    let subs = cb.sub_questions.expect("batch populates sub_questions");
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].question, "Color?");
    assert_eq!(subs[0].options, vec!["red".to_string(), "blue".to_string()]);
    assert_eq!(subs[1].question, "Why?");
    assert!(subs[1].options.is_empty());

    let (event_cb, question, options, subs) = ask_event(&events);
    assert_eq!(event_cb, callback_id);
    assert!(
        question.is_empty() && options.is_empty(),
        "batch event must leave scalar question/options empty"
    );
    assert_eq!(subs, ["Color?", "Why?"]);
}

#[tokio::test]
async fn exec_rejects_empty_questions() {
    let (result, events, _pool) = ask_user(json!({ "questions": [] })).await;
    result.err();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, SystemEvent::AgentAskUser { .. })),
        "a rejected ask must not emit AgentAskUser"
    );
}

/// Models double-encode the array, or genai's OpenAI-compat fallback leaves
/// the whole args as one string; both must be repaired, not looped on.
#[tokio::test]
async fn exec_tolerates_json_encoded_questions() {
    let args = json!({
        "questions": "[{\"question\": \"Pick a color\", \"options\": [\"red\", \"blue\"]}]"
    });
    let (result, events, pool) = ask_user(args).await;
    let callback_id = result.ok()["callback_id"].as_str().unwrap().to_string();
    let cb = callback_row(&pool, &callback_id).await;
    assert_eq!(cb.question.as_deref(), Some("Pick a color"));
    ask_event(&events);

    let args = json!("{\"questions\": [{\"question\": \"Pick a color\"}]}");
    let (result, _, _) = ask_user(args).await;
    assert!(result.ok()["callback_id"].is_string());
}

#[tokio::test]
async fn exec_unparseable_questions_string_gets_corrective_error() {
    let (result, _, _) = ask_user(json!({"questions": "definitely not json"})).await;
    let error = result.err();
    assert!(error.contains("arrived as a string"), "{error}");
    assert!(error.contains("Do not JSON-encode"), "{error}");
}
