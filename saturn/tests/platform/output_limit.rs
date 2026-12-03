use saturn::db;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

const MODEL: &str = "claude-opus-4-8";
const NOTICE: &str = "hit the model's output-token limit";
const CUT_OFF: &str = "arguments were cut off by the output limit";

fn event(value: Value) -> String {
    format!(
        "event: {}\ndata: {value}\n\n",
        value["type"].as_str().unwrap()
    )
}

/// Anthropic stream of `blocks` ending with `stop`; a tool block's `partial`
/// is streamed verbatim as its (possibly unparseable) input JSON, and a
/// thinking block gets no signature, as when the limit cuts it off.
fn anthropic(blocks: &[Value], stop: &str) -> String {
    let mut s = event(
        json!({"type":"message_start", "message":{"id":"fixture", "type":"message",
        "role":"assistant", "model":MODEL, "content":[], "usage":{"input_tokens":3,"output_tokens":0}}}),
    );
    for (index, block) in blocks.iter().enumerate() {
        let (start, delta) = match block["type"].as_str().unwrap() {
            "text" => (
                json!({"type":"text","text":""}),
                json!({"type":"text_delta","text":block["text"]}),
            ),
            "thinking" => (
                json!({"type":"thinking","thinking":""}),
                json!({"type":"thinking_delta","thinking":block["thinking"]}),
            ),
            _ => (
                json!({"type":"tool_use","id":block["id"],"name":block["name"],"input":{}}),
                json!({"type":"input_json_delta","partial_json":block["partial"]}),
            ),
        };
        s += &event(json!({"type":"content_block_start","index":index,"content_block":start}));
        s += &event(json!({"type":"content_block_delta","index":index,"delta":delta}));
        s += &event(json!({"type":"content_block_stop","index":index}));
    }
    s += &event(
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":5}}),
    );
    s += &event(json!({"type":"message_stop"}));
    s
}

fn text(t: &str) -> Value {
    json!({"type":"text","text":t})
}

/// Serves `responses` in order, then repeats the last one.
#[derive(Clone)]
struct Script {
    responses: Vec<String>,
    next: Arc<AtomicUsize>,
}

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let index = self.next.fetch_add(1, Ordering::SeqCst);
        let body = self.responses.get(index).or(self.responses.last()).unwrap();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body.clone())
    }
}

async fn server(responses: Vec<String>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(Script {
            responses,
            next: Arc::new(AtomicUsize::new(0)),
        })
        .mount(&server)
        .await;
    server
}

async fn setup(server: &MockServer) -> (saturn::api::AppState, saturn::executor::ExecutorContext) {
    let (_, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let client = super::tool_argument_stream::client_builder(format!("{}/", server.uri()))
        .build()
        .unwrap();
    let mut ctx = super::tool_argument_stream::executor(&state, client);
    ctx.model = Arc::new(MODEL.into());
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "fixture-key".into(),
    );
    (state, ctx)
}

async fn run(ctx: &saturn::executor::ExecutorContext, agent: &db::Agent) {
    crate::common::create_test_message(&ctx.pool, &agent.id, "write it all").await;
    let (_tx, rx) = tokio::sync::watch::channel(None);
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        ctx.execute(agent.clone(), rx),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.body_json().unwrap())
        .collect()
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

fn assert_continued(rows: &[(String, String)]) {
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

#[tokio::test]
async fn a_length_stop_continues_within_the_same_turn() {
    let server = server(vec![
        anthropic(&[text("first half")], "max_tokens"),
        anthropic(&[text("second half")], "end_turn"),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 2, "one continuation request in the same turn");
    let replay = bodies[1]["messages"].as_array().unwrap();
    assert!(replay
        .iter()
        .any(|m| m["role"] == "assistant" && m.to_string().contains("first half")));
    assert_eq!(replay.last().unwrap()["role"], "user");
    assert!(replay.last().unwrap().to_string().contains(NOTICE));
    assert!(!bodies[1]["system"].to_string().contains(NOTICE));
    assert_continued(&history(&state.pool, &agent.id).await);
}

#[tokio::test]
async fn a_second_length_stop_ends_the_turn_with_the_notice() {
    let server = server(vec![
        anthropic(&[text("first half")], "max_tokens"),
        anthropic(&[text("second half")], "max_tokens"),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    assert_eq!(bodies(&server).await.len(), 2, "exactly one continuation");
    let rows = history(&state.pool, &agent.id).await;
    let (role, last) = rows.last().unwrap();
    assert_eq!(role, "User");
    assert!(last.contains(NOTICE), "{rows:?}");
    assert!(rows.iter().any(|(_, t)| t == "second half"));
}

#[tokio::test]
async fn a_cut_off_tool_call_is_not_run_and_replays_as_an_object() {
    let dir = tempfile::tempdir().unwrap();
    let cut = json!({"type":"tool_use","id":"toolu_cut","name":"write_file",
        "partial":r#"{"path":"a.txt","content":"hal"#});
    let server = server(vec![
        anthropic(&[text("writing"), cut], "max_tokens"),
        anthropic(&[text("resent smaller")], "end_turn"),
    ])
    .await;
    let (state, mut ctx) = setup(&server).await;
    ctx.workspace_dir = Some(dir.path().to_path_buf());
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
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

    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    let replay = bodies[1]["messages"].to_string();
    let messages: Vec<Value> = bodies[1]["messages"].as_array().unwrap().clone();
    let tool_use = messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .find(|c| c["type"] == "tool_use")
        .unwrap_or_else(|| panic!("tool_use replayed: {replay}"));
    assert_eq!(tool_use["input"], json!({}));
    assert!(replay.contains(CUT_OFF), "{replay}");
}

#[tokio::test]
async fn a_fork_continues_and_answers_with_the_whole_reply() {
    let server = server(vec![
        anthropic(&[text("first half")], "max_tokens"),
        anthropic(&[text("second half")], "end_turn"),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let parent = crate::common::create_test_agent(&state.pool, "parent", None).await;
    let fork = db::create_ephemeral_agent(
        &state.pool,
        "fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        None,
    )
    .await
    .unwrap();
    run(&ctx, &fork).await;

    assert_eq!(bodies(&server).await.len(), 2);
    assert_continued(&history(&state.pool, &fork.id).await);
}

async fn sent_output_limit(reported: Option<u32>, user: Option<u32>) -> Value {
    let gemini = json!({"candidates":[{"content":{"parts":[{"text":"done"}],"role":"model"},
        "finishReason":"STOP"}]});
    let server = server(vec![format!("data: {gemini}\n\n")]).await;
    let (state, mut ctx) = setup(&server).await;
    ctx.model = Arc::new("gemini::gemini-3.7-flash".into());
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Gemini,
        "fixture-key".into(),
    );
    ctx.max_output_tokens = reported;
    ctx.max_output_override = user;
    let agent = crate::common::create_test_agent(&state.pool, "sized", None).await;
    run(&ctx, &agent).await;
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 1);
    bodies[0]["generationConfig"]["maxOutputTokens"].clone()
}

#[tokio::test]
async fn the_output_limit_is_override_then_reported_then_provider_default() {
    assert_eq!(sent_output_limit(None, None).await, Value::Null);
    assert_eq!(sent_output_limit(Some(12_000), None).await, json!(12_000));
    assert_eq!(
        sent_output_limit(Some(12_000), Some(9_000)).await,
        json!(9_000)
    );
    assert_eq!(sent_output_limit(None, Some(50_000)).await, json!(50_000));
}

#[tokio::test]
async fn anthropic_turns_send_the_users_limit_under_the_reported_cap() {
    let server = server(vec![anthropic(&[text("done")], "end_turn")]).await;
    let (state, mut ctx) = setup(&server).await;
    ctx.max_output_tokens = Some(128_000);
    ctx.max_output_override = Some(20_000);
    let agent = crate::common::create_test_agent(&state.pool, "sized", None).await;
    run(&ctx, &agent).await;
    assert_eq!(bodies(&server).await[0]["max_tokens"], json!(20_000));
}

fn cut_call() -> Value {
    json!({"type":"tool_use","id":"toolu_cut","name":"write_file",
        "partial":r#"{"path":"a.txt","content":"hal"#})
}

#[tokio::test]
async fn a_cut_tool_call_after_a_continuation_ends_the_turn() {
    let server = server(vec![
        anthropic(&[text("first half")], "max_tokens"),
        anthropic(&[text("second"), cut_call()], "max_tokens"),
        anthropic(&[text("never asked")], "end_turn"),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    assert_eq!(bodies(&server).await.len(), 2, "no second continuation");
    let rows = history(&state.pool, &agent.id).await;
    assert!(rows.last().unwrap().1.contains(NOTICE), "{rows:?}");
}

#[tokio::test]
async fn a_cut_tool_call_spends_the_turns_continuation() {
    let server = server(vec![
        anthropic(&[text("writing"), cut_call()], "max_tokens"),
        anthropic(&[text("resent half")], "max_tokens"),
        anthropic(&[text("never asked")], "end_turn"),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    assert_eq!(bodies(&server).await.len(), 2);
    let rows = history(&state.pool, &agent.id).await;
    assert!(rows.last().unwrap().1.contains(NOTICE), "{rows:?}");
}

#[tokio::test]
async fn the_last_tool_round_does_not_continue() {
    let server = server(vec![
        anthropic(&[text("first half")], "max_tokens"),
        anthropic(&[text("never asked")], "end_turn"),
    ])
    .await;
    let (state, mut ctx) = setup(&server).await;
    ctx.tools_config.max_tool_rounds = 1;
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    assert_eq!(bodies(&server).await.len(), 1);
    let rows = history(&state.pool, &agent.id).await;
    assert!(rows.last().unwrap().1.contains(NOTICE), "{rows:?}");
}

#[tokio::test]
async fn unsigned_thinking_cut_off_is_dropped_before_continuing() {
    let server = server(vec![
        anthropic(
            &[json!({"type":"thinking","thinking":"pondering"})],
            "max_tokens",
        ),
        anthropic(&[text("answer")], "end_turn"),
    ])
    .await;
    let (state, ctx) = setup(&server).await;
    let agent = crate::common::create_test_agent(&state.pool, "writer", None).await;
    run(&ctx, &agent).await;

    let bodies = bodies(&server).await;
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
        .filter(|m| m.role == genai::chat::ChatRole::Assistant)
        .collect();
    assert_eq!(assistants.len(), 1, "{stored:?}");
    assert_eq!(
        assistants[0].content.joined_texts().as_deref(),
        Some("answer")
    );
}

#[tokio::test]
async fn a_user_limit_is_clamped_to_the_window_above_the_threshold() {
    let server = server(vec![anthropic(&[text("done")], "end_turn")]).await;
    let (state, mut ctx) = setup(&server).await;
    ctx.context_config = saturn::config::ContextConfig {
        max_tokens: 200_000,
        compact_threshold: 136_000,
        compact_tail_tokens: 30_000,
    };
    ctx.max_output_tokens = Some(128_000);
    ctx.max_output_override = Some(100_000);
    let agent = crate::common::create_test_agent(&state.pool, "sized", None).await;
    run(&ctx, &agent).await;
    assert_eq!(bodies(&server).await[0]["max_tokens"], json!(64_000));
}
