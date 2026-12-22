use crate::common::{
    anthropic_sse, create_test_agent, create_test_message, fork, llm_requests, run_turn,
    test_app_with_config_and_state, test_config, test_executor, InOrder,
};
use genai::chat::ChatRole;
use saturn::api::AppState;
use saturn::db;
use saturn::executor::ExecutorContext;
use serde_json::{json, Value};
use wiremock::{matchers::method, Mock, MockServer};

const MODEL: &str = "claude-opus-4-8";
const NOTICE: &str = "hit the model's output-token limit";
const CUT_OFF: &str = "arguments were cut off by the output limit";

fn text(t: &str) -> Value {
    json!({"type":"text","text":t})
}

/// A tool call whose input JSON the output limit cut off mid-string.
fn cut_call() -> Value {
    json!({"type":"tool_use","id":"toolu_cut","name":"write_file",
        "input":r#"{"path":"a.txt","content":"hal"#})
}

/// Serves `bodies` in order, then repeats the last one; a trailing body the
/// turn must never reach shows up only in the request count.
async fn server(bodies: Vec<String>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(InOrder::repeat_last(bodies))
        .mount(&server)
        .await;
    server
}

async fn setup(server: &MockServer) -> (AppState, ExecutorContext) {
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let ctx = test_executor(&state, MODEL, &format!("{}/", server.uri()));
    (state, ctx)
}

async fn run(ctx: &ExecutorContext, agent: &db::Agent) {
    create_test_message(&ctx.pool, &agent.id, "write it all").await;
    run_turn(ctx, agent).await;
}

/// `(role, joined text)` per stored history row.
async fn history(pool: &sqlx::SqlitePool, agent_id: &str) -> Vec<(String, String)> {
    db::get_history_messages(pool, agent_id)
        .await
        .unwrap()
        .iter()
        .map(|m| {
            (
                format!("{:?}", m.role),
                m.content.joined_texts().unwrap_or_default(),
            )
        })
        .collect()
}

/// One continuation per turn after a length stop; the notice goes in a user
/// message, never the system prompt, and a fork answers with the whole reply.
#[tokio::test]
async fn a_length_stop_continues_within_the_same_turn() {
    for is_fork in [false, true] {
        let server = server(vec![
            anthropic_sse(&[text("first half")], Some("max_tokens")),
            anthropic_sse(&[text("second half")], Some("end_turn")),
        ])
        .await;
        let (state, ctx) = setup(&server).await;
        let mut agent = create_test_agent(&state.pool, "writer", None).await;
        if is_fork {
            agent = fork(&state.pool, "fork", &agent, None).await;
        }
        run(&ctx, &agent).await;

        let bodies = llm_requests(&server).await;
        assert_eq!(bodies.len(), 2, "one continuation request, fork={is_fork}");
        let replay = bodies[1]["messages"].as_array().unwrap();
        assert!(replay
            .iter()
            .any(|m| m["role"] == "assistant" && m.to_string().contains("first half")));
        assert_eq!(replay.last().unwrap()["role"], "user");
        assert!(replay.last().unwrap().to_string().contains(NOTICE));
        assert!(!bodies[1]["system"].to_string().contains(NOTICE));

        let rows = history(&state.pool, &agent.id).await;
        let texts: Vec<_> = rows.iter().map(|(_, t)| t.as_str()).collect();
        let first = texts.iter().position(|t| *t == "first half").unwrap();
        assert!(texts[first + 1].contains(NOTICE), "{rows:?}");
        assert_eq!(texts[first + 2], "second half", "{rows:?}");
        assert_eq!(
            rows.len(),
            first + 3,
            "the turn ends on the answer: {rows:?}"
        );
    }
}

/// A turn gets one continuation: a second length stop, a cut call after the
/// continuation, a cut call that spent it, and the last tool round all end
/// the turn on the notice.
#[tokio::test]
async fn a_spent_continuation_ends_the_turn_with_the_notice() {
    for (script, max_tool_rounds, requests, answer, why) in [
        (
            vec![
                anthropic_sse(&[text("first half")], Some("max_tokens")),
                anthropic_sse(&[text("second half")], Some("max_tokens")),
            ],
            None,
            2,
            Some("second half"),
            "a second length stop",
        ),
        (
            vec![
                anthropic_sse(&[text("first half")], Some("max_tokens")),
                anthropic_sse(&[text("second"), cut_call()], Some("max_tokens")),
                anthropic_sse(&[text("never asked")], Some("end_turn")),
            ],
            None,
            2,
            None,
            "a cut call after a continuation",
        ),
        (
            vec![
                anthropic_sse(&[text("writing"), cut_call()], Some("max_tokens")),
                anthropic_sse(&[text("resent half")], Some("max_tokens")),
                anthropic_sse(&[text("never asked")], Some("end_turn")),
            ],
            None,
            2,
            None,
            "a cut call spends the turn's continuation",
        ),
        (
            vec![
                anthropic_sse(&[text("first half")], Some("max_tokens")),
                anthropic_sse(&[text("never asked")], Some("end_turn")),
            ],
            Some(1),
            1,
            None,
            "the last tool round does not continue",
        ),
    ] {
        let server = server(script).await;
        let (state, mut ctx) = setup(&server).await;
        if let Some(rounds) = max_tool_rounds {
            ctx.tools_config.max_tool_rounds = rounds;
        }
        let agent = create_test_agent(&state.pool, "writer", None).await;
        run(&ctx, &agent).await;

        assert_eq!(llm_requests(&server).await.len(), requests, "{why}");
        let rows = history(&state.pool, &agent.id).await;
        let (role, last) = rows.last().unwrap();
        assert!(last.contains(NOTICE), "{why}: {rows:?}");
        if let Some(answer) = answer {
            assert_eq!(role, "User", "{why}");
            assert!(rows.iter().any(|(_, t)| t == answer), "{why}: {rows:?}");
        }
    }
}

#[tokio::test]
async fn a_cut_off_tool_call_is_not_run_and_replays_as_an_object() {
    let dir = tempfile::tempdir().unwrap();
    let server = server(vec![
        anthropic_sse(&[text("writing"), cut_call()], Some("max_tokens")),
        anthropic_sse(&[text("resent smaller")], Some("end_turn")),
    ])
    .await;
    let (state, mut ctx) = setup(&server).await;
    ctx.workspace_dir = Some(dir.path().to_path_buf());
    let agent = create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "a cut-off call must not run"
    );
    let stored = db::get_history_messages(&state.pool, &agent.id)
        .await
        .unwrap();
    let calls: Vec<_> = stored.iter().flat_map(|m| m.content.tool_calls()).collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].fn_arguments, json!({}));
    let results: Vec<_> = stored
        .iter()
        .flat_map(|m| m.content.tool_responses())
        .collect();
    assert_eq!(results.len(), 1);
    assert!(results[0].content.contains(CUT_OFF), "{:?}", results[0]);

    let bodies = llm_requests(&server).await;
    assert_eq!(bodies.len(), 2);
    let replay = bodies[1]["messages"].to_string();
    let tool_use = bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .find(|c| c["type"] == "tool_use")
        .unwrap_or_else(|| panic!("tool_use replayed: {replay}"));
    assert_eq!(tool_use["input"], json!({}));
    assert!(replay.contains(CUT_OFF), "{replay}");
}

#[tokio::test]
async fn the_output_limit_is_override_then_reported_then_provider_default() {
    let gemini = json!({"candidates":[{"content":{"parts":[{"text":"done"}],"role":"model"},
        "finishReason":"STOP"}]});
    for (reported, user, expected) in [
        (None, None, Value::Null),
        (Some(12_000), None, json!(12_000)),
        (Some(12_000), Some(9_000), json!(9_000)),
        (None, Some(50_000), json!(50_000)),
    ] {
        let server = server(vec![format!("data: {gemini}\n\n")]).await;
        let (_, state) = test_app_with_config_and_state(test_config()).await;
        let endpoint = format!("{}/", server.uri());
        let ctx = ExecutorContext {
            max_output_tokens: reported,
            max_output_override: user,
            ..test_executor(&state, "gemini::gemini-3.7-flash", &endpoint)
        };
        let agent = create_test_agent(&state.pool, "sized", None).await;
        run(&ctx, &agent).await;
        let bodies = llm_requests(&server).await;
        assert_eq!(bodies.len(), 1);
        let sent = &bodies[0]["generationConfig"]["maxOutputTokens"];
        assert_eq!(sent, &expected, "reported={reported:?} user={user:?}");
    }
}

/// Anthropic sends the user's limit under the reported cap, clamped to the
/// window above the compaction threshold (200k - 136k = 64k).
#[tokio::test]
async fn anthropic_turns_send_the_users_limit_clamped_to_the_window() {
    let window = saturn::config::ContextConfig {
        max_tokens: 200_000,
        compact_threshold: 136_000,
        compact_tail_tokens: 30_000,
    };
    for (context, user, expected) in [(None, 20_000, 20_000), (Some(window), 100_000, 64_000)] {
        let server = server(vec![anthropic_sse(&[text("done")], Some("end_turn"))]).await;
        let (state, mut ctx) = setup(&server).await;
        if let Some(context) = context {
            ctx.context_config = context;
        }
        ctx.max_output_tokens = Some(128_000);
        ctx.max_output_override = Some(user);
        let agent = create_test_agent(&state.pool, "sized", None).await;
        run(&ctx, &agent).await;
        let sent = &llm_requests(&server).await[0]["max_tokens"];
        assert_eq!(sent, &json!(expected), "user limit {user}");
    }
}

#[tokio::test]
async fn unsigned_thinking_cut_off_is_dropped_before_continuing() {
    let server = server(vec![
        anthropic_sse(
            &[json!({"type":"thinking","thinking":"pondering"})],
            Some("max_tokens"),
        ),
        anthropic_sse(&[text("answer")], Some("end_turn")),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let agent = create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    let bodies = llm_requests(&server).await;
    assert_eq!(bodies.len(), 2, "the turn continues past the fragment");
    let replay = bodies[1]["messages"].as_array().unwrap();
    assert!(
        replay.iter().all(|m| m["role"] != "assistant"),
        "an empty assistant turn is a 400: {replay:?}"
    );
    assert!(
        replay
            .windows(2)
            .all(|pair| pair[0]["role"] != pair[1]["role"]),
        "roles must alternate: {replay:?}"
    );
    let stored = db::get_history_messages(&state.pool, &agent.id)
        .await
        .unwrap();
    let assistants: Vec<_> = stored
        .iter()
        .filter(|m| m.role == ChatRole::Assistant)
        .collect();
    assert_eq!(assistants.len(), 1, "{stored:?}");
    assert_eq!(
        assistants[0].content.joined_texts().as_deref(),
        Some("answer")
    );
}
