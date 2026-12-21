//! Kit self-test: the mock-LLM frame builders drive real executor turns, and
//! the tool rig unwraps both outcomes. Not declared by `common/mod.rs`; one
//! binary includes it so it runs once.

use crate::common::{
    anthropic_sse, create_test_agent, create_test_message, llm_requests, mock_llm, openai_chat_sse,
    openai_tool_call, run_turn, test_app_with_config_and_state, test_config, test_executor,
    test_pool, ToolResultExt, ToolRig,
};
use saturn::db;
use serde_json::{json, Value};
use std::sync::Arc;

/// Runs one turn of a fresh agent against `bodies`; returns the provider
/// request bodies and the final assistant text.
async fn turn(model: &str, effort: &str, path: &str, bodies: Vec<String>) -> (Vec<Value>, String) {
    let server = mock_llm(bodies).await;
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "kit", None).await;
    create_test_message(&state.pool, &agent.id, "go").await;
    let mut ctx = test_executor(&state, model, &format!("{}{path}", server.uri()));
    ctx.reasoning_effort = Arc::new(effort.into());
    run_turn(&ctx, &agent).await;
    let history = db::get_history_messages(&state.pool, &agent.id)
        .await
        .unwrap();
    let last = history.last().unwrap().content.joined_texts();
    (llm_requests(&server).await, last.unwrap_or_default())
}

fn messages(request: &Value) -> &[Value] {
    request["messages"].as_array().unwrap()
}

#[tokio::test]
async fn anthropic_frames_replay_thinking_text_and_tool_use() {
    let first = [
        json!({"type":"thinking", "thinking":"plan", "signature":"sig-1"}),
        json!({"type":"text", "text":"looking"}),
        json!({"type":"tool_use", "id":"toolu_1", "name":"search_agents",
            "input":{"query":"kit"}}),
    ];
    let done = anthropic_sse(&[json!({"type":"text", "text":"done"})], None);
    let bodies = vec![anthropic_sse(&first, None), done];
    let (requests, last) = turn("claude-opus-4-8", "high", "/", bodies).await;

    assert_eq!(last, "done");
    let replay = messages(&requests[1]);
    let assistant = replay.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["content"], json!(first));
    let results: Vec<_> = replay
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_use_id"], "toolu_1");
}

#[tokio::test]
async fn openai_chat_frames_replay_the_tool_call() {
    let call = openai_tool_call(0, "call_1", "search_agents", json!({"query":"kit"}));
    let bodies = vec![
        openai_chat_sse("looking", &[call]),
        openai_chat_sse("done", &[]),
    ];
    let (requests, last) = turn("openai::gpt-4o", "off", "/v1/", bodies).await;

    assert_eq!(last, "done");
    let replay = messages(&requests[1]);
    let assistant = replay.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        "search_agents"
    );
    let tool = replay.iter().find(|m| m["role"] == "tool").unwrap();
    assert_eq!(tool["tool_call_id"], "call_1");
}

#[tokio::test]
async fn tool_rig_unwraps_success_and_error() {
    let pool = test_pool().await;
    let caller = create_test_agent(&pool, "caller", None).await;
    let other = create_test_agent(&pool, "other", None).await;
    let rig = ToolRig::new(&pool);

    let found = rig.run(&caller.id, "search_agents", json!({})).await.ok();
    assert!(found.to_string().contains(&other.id), "{found}");
    let error = rig.run(&caller.id, "no_such_tool", json!({})).await.err();
    assert_eq!(error, "Unknown tool: no_such_tool");
}
