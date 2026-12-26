use crate::common::{
    agent_row, anthropic_sse, ask_callback, callback_row, create_test_agent, create_test_message,
    fork, llm_requests, run_turn, sse_events, test_app_with_config_and_state, test_config,
    test_executor, InOrder,
};
use crate::support::attached_integration;
use genai::chat::ChatRole;
use saturn::api::AppState;
use saturn::db;
use saturn::executor::{ExecutorContext, ExecutorError};
use serde_json::{json, Value};
use wiremock::{matchers::method, Mock, MockServer};

const MODEL: &str = "claude-opus-4-8";
const CHAT: &str = "openai::gpt-4o";
const RESPONSES: &str = "openai_resp::gpt-5.6";
const GEMINI: &str = "gemini::gemini-3.7-flash";
const NOTICE: &str = "hit the model's output-token limit";
const CUT_OFF: &str = "arguments were cut off by the output limit";
const INCOMPLETE: &str = "This call did not run";
const PARTIAL: &str = r#"{"text":"half of the mes"#;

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

/// Whoever asked a fork gets both halves, however long the first one is.
#[tokio::test]
async fn a_long_answer_that_was_cut_off_reaches_the_asker_whole() {
    let first = "first half ".repeat(8_000);
    for reply in [vec![text(&first)], vec![text(&first), cut_call()]] {
        let server = server(vec![
            anthropic_sse(&reply, Some("max_tokens")),
            anthropic_sse(&[text("second half")], Some("end_turn")),
        ])
        .await;
        let (state, mut ctx) = setup(&server).await;
        let uploads = tempfile::tempdir().unwrap();
        ctx.uploads_dir = uploads.path().display().to_string();
        let pool = &state.pool;
        let target = create_test_agent(pool, "writer", None).await;
        let id = fork(pool, "fork", &target, None).await.id;
        let asker = db::MessageSender::System;
        let ask = ask_callback(pool, &asker, Some(&id), 60, "all of it?").await;
        db::set_agent_spawn_callback_id(pool, &id, &ask.id)
            .await
            .unwrap();
        run(&ctx, &agent_row(pool, &id).await).await;
        let answer = callback_row(pool, &ask.id).await.response_payload.unwrap();
        assert!(answer.starts_with(first.trim_end()), "{answer:.200}");
        assert!(answer.ends_with("second half"));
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
            ..test_executor(&state, GEMINI, &endpoint)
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
    assert_eq!(replay.len(), 2, "one message for each row: {replay:?}");
    for (message, text) in replay.iter().zip(["write it all", NOTICE]) {
        assert_eq!(message["role"], "user", "{replay:?}");
        assert!(message["content"].to_string().contains(text), "{replay:?}");
    }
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

/// A reply on `model`'s wire: `said`, then one `post_hook` call per
/// `(id, raw arguments)`, then the provider's own `stop` reason, if any.
fn reply(model: &str, said: &str, calls: &[(&str, &str)], stop: &str) -> String {
    if model == MODEL {
        let mut blocks = vec![text(said)];
        blocks.extend(
            calls
                .iter()
                .map(|(id, raw)| json!({"type":"tool_use","id":id,"name":"post_hook","input":raw})),
        );
        let body = anthropic_sse(&blocks, Some(stop));
        if !matches!(stop, "max_tokens" | "refusal") {
            return body;
        }
        // Anthropic never closes the block its reply stopped in.
        let close = json!({"type":"content_block_stop","index":calls.len()});
        return body.replace(&sse_events(&[close]), "");
    }
    if model == CHAT {
        let calls: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(index, (id, raw))| {
                json!({"index":index,"id":id,"type":"function",
                    "function":{"name":"post_hook","arguments":raw}})
            })
            .collect();
        let choice = json!({"index":0,"delta":{"content":said,"tool_calls":calls},
            "finish_reason":(!stop.is_empty()).then_some(stop)});
        return format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[choice]}));
    }
    let mut events = vec![json!({"type":"response.output_text.delta","delta":said})];
    for (index, (id, raw)) in calls.iter().enumerate() {
        let item = json!({"type":"function_call","id":id,"call_id":id,"name":"post_hook",
            "arguments":""});
        events.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
        events.push(json!({"type":"response.function_call_arguments.delta",
            "output_index":index,"item_id":id,"delta":raw}));
    }
    let status = if stop == "completed" {
        stop
    } else {
        "incomplete"
    };
    events.push(
        json!({"type":format!("response.{status}"), "response":{"id":"fixture",
        "status":status,"model":"gpt-5.6","incomplete_details":{"reason":stop}}}),
    );
    sse_events(&events)
}

struct HookedTurn {
    outcome: Result<(), ExecutorError>,
    /// Bodies the `post_hook` integration received.
    posts: Vec<Value>,
    requests: Vec<Value>,
    state: AppState,
    agent: db::Agent,
}

/// One turn of an agent holding an HTTP integration; the provider serves
/// `replies` in order, then repeats the last one.
async fn hooked_turn(model: &str, replies: Vec<String>) -> HookedTurn {
    // SAFETY: never unset, and no test in this binary expects the SSRF guard
    // to reject a URL.
    unsafe { std::env::set_var(saturn::tools::ssrf_guard::TEST_BYPASS_ENV, "1") };
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    let provider = server(replies).await;
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "poster", None).await;
    let config = json!({"url":hook.uri(),"method":"POST","headers":{},"auth_kind":"none",
        "body_schema":{"type":"object","properties":{"text":{"type":"string"}}},
        "credential_status":"n_a","tool_name":"post_hook","tool_description":"Post"});
    attached_integration(&state.pool, &agent.id, "http", "Hook", config).await;
    create_test_message(&state.pool, &agent.id, "post it").await;
    let ctx = test_executor(&state, model, &format!("{}/", provider.uri()));
    let (_interrupt, rx) = tokio::sync::watch::channel(None);
    let outcome = ctx.execute(agent.clone(), rx).await;
    HookedTurn {
        outcome,
        posts: llm_requests(&hook).await,
        requests: llm_requests(&provider).await,
        state,
        agent,
    }
}

type ById<T> = Vec<(String, T)>;

/// `(id, arguments)` per tool call and `(id, content)` per tool result that a
/// provider request carries, on any wire.
fn replayed(request: &Value) -> (ById<Value>, ById<String>) {
    let (mut calls, mut results) = (vec![], vec![]);
    let items = request["messages"]
        .as_array()
        .or(request["input"].as_array());
    let parts = items.unwrap().iter().flat_map(|item| {
        let nested = ["content", "tool_calls"].map(|key| item[key].as_array());
        std::iter::once(item).chain(nested.into_iter().flatten().flatten())
    });
    for part in parts {
        let id = |key: &str| part[key].as_str().unwrap().to_string();
        let parse = |raw: &Value| serde_json::from_str(raw.as_str().unwrap()).unwrap();
        match part["type"].as_str().or(part["role"].as_str()) {
            Some("tool_use") => calls.push((id("id"), part["input"].clone())),
            Some("function") => calls.push((id("id"), parse(&part["function"]["arguments"]))),
            Some("function_call") => calls.push((id("call_id"), parse(&part["arguments"]))),
            Some("tool_result") => results.push((id("tool_use_id"), part["content"].to_string())),
            Some("tool") => results.push((id("tool_call_id"), part["content"].to_string())),
            Some("function_call_output") => {
                results.push((id("call_id"), part["output"].to_string()))
            }
            _ => {}
        }
    }
    (calls, results)
}

/// Only the whole call runs, whatever stop reason the reply ends on, and the
/// next request pairs both calls with a result.
#[tokio::test]
async fn a_partial_call_never_runs_on_any_wire() {
    for (model, stop, broken, error) in [
        (RESPONSES, "content_filter", PARTIAL, INCOMPLETE),
        (RESPONSES, "content_filter", "", INCOMPLETE),
        (RESPONSES, "max_output_tokens", PARTIAL, CUT_OFF),
        (RESPONSES, "completed", "{oops}", INCOMPLETE),
        (CHAT, "content_filter", PARTIAL, INCOMPLETE),
        (CHAT, "length", PARTIAL, CUT_OFF),
        (CHAT, "length", "", CUT_OFF),
        (CHAT, "insufficient_system_resource", "", INCOMPLETE),
        (CHAT, "", "", INCOMPLETE),
        (CHAT, "tool_calls", "[1]", INCOMPLETE),
        (MODEL, "max_tokens", PARTIAL, CUT_OFF),
        (MODEL, "max_tokens", "", CUT_OFF),
        (MODEL, "tool_use", PARTIAL, INCOMPLETE),
    ] {
        let case = format!("{model} {stop} {broken:?}");
        let calls = [("whole", r#"{"text":"whole"}"#), ("broken", broken)];
        let replies = vec![
            reply(model, "posting", &calls, stop),
            reply(model, "done", &[], "completed"),
        ];
        let turn = hooked_turn(model, replies).await;
        turn.outcome.unwrap();
        assert_eq!(turn.posts, [json!({"text":"whole"})], "{case}");

        assert_eq!(turn.requests.len(), 2, "{case}");
        let (calls, results) = replayed(&turn.requests[1]);
        let expected = [
            ("whole".to_string(), json!({"text":"whole"})),
            ("broken".to_string(), json!({})),
        ];
        assert_eq!(calls, expected, "{case}");
        let ids: Vec<_> = results.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["whole", "broken"], "{case}");
        assert!(!results[0].1.contains("error"), "{case}: {results:?}");
        assert!(results[1].1.contains(error), "{case}: {results:?}");

        let stored = db::get_history_messages(&turn.state.pool, &turn.agent.id)
            .await
            .unwrap();
        let calls = stored.iter().flat_map(|m| m.content.tool_calls());
        let calls: Vec<_> = calls
            .map(|call| (call.call_id.clone(), call.fn_arguments.clone()))
            .collect();
        assert_eq!(calls, expected, "{case}");
        let results = stored.iter().flat_map(|m| m.content.tool_responses());
        let results: Vec<_> = results.map(|result| &result.content).collect();
        assert_eq!(results.len(), 2, "{case}");
        assert!(results[1].contains(error), "{case}: {results:?}");
    }
}

#[tokio::test]
async fn empty_and_double_encoded_arguments_still_run() {
    let double_encoded = json!(r#"{"text":"hi"}"#).to_string();
    for (model, stop) in [
        (RESPONSES, "completed"),
        (CHAT, "tool_calls"),
        (MODEL, "tool_use"),
    ] {
        for (raw, expected) in [
            ("", json!({})),
            ("null", json!({})),
            (&double_encoded, json!({"text":"hi"})),
        ] {
            let replies = vec![
                reply(model, "posting", &[("call", raw)], stop),
                reply(model, "done", &[], "completed"),
            ];
            let turn = hooked_turn(model, replies).await;
            turn.outcome.unwrap();
            let case = format!("{model} {raw:?}");
            assert_eq!(turn.posts, std::slice::from_ref(&expected), "{case}");
            let (calls, results) = replayed(&turn.requests[1]);
            assert_eq!(calls, [("call".to_string(), expected)], "{case}");
            assert!(!results[0].1.contains("error"), "{case}: {results:?}");
        }
    }
}

#[tokio::test]
async fn a_refusal_inside_a_call_runs_nothing() {
    let calls = [("whole", r#"{"text":"whole"}"#), ("broken", PARTIAL)];
    let turn = hooked_turn(MODEL, vec![reply(MODEL, "posting", &calls, "refusal")]).await;
    assert!(matches!(turn.outcome, Err(ExecutorError::Refusal { .. })));
    assert_eq!(turn.posts, Vec::<Value>::new());
}

/// Repeats of one malformed call trip the identical-failure breaker without
/// ending the turn or counting against a genuine no-argument call.
#[tokio::test]
async fn malformed_calls_fail_apart_from_a_no_argument_call() {
    let raws = [PARTIAL, PARTIAL, PARTIAL, PARTIAL, ""];
    let ids = ["one", "two", "three", "four", "five"];
    let mut replies: Vec<_> = std::iter::zip(ids, raws)
        .map(|call| reply(CHAT, "posting", &[call], "tool_calls"))
        .collect();
    replies.push(reply(CHAT, "done", &[], "stop"));
    let turn = hooked_turn(CHAT, replies).await;
    turn.outcome.unwrap();

    assert_eq!(turn.posts, [json!({})]);
    assert_eq!(turn.requests.len(), 6);
    let (_, results) = replayed(&turn.requests[5]);
    let breaker = "has failed 3 times with identical arguments";
    let expected = [INCOMPLETE, INCOMPLETE, INCOMPLETE, breaker];
    for (result, expected) in std::iter::zip(&results, expected) {
        assert!(result.1.contains(expected), "{expected}: {results:?}");
    }
    assert!(!results[4].1.contains("error"), "{results:?}");
    let rows = history(&turn.state.pool, &turn.agent.id).await;
    assert_eq!(rows.last().unwrap().1, "done", "{rows:?}");
}

/// Filtered text is kept, marked and never continued; a filtered call gets
/// one retry; a reply without text leaves only the notice.
#[tokio::test]
async fn a_content_filter_ends_the_turn_with_the_notice() {
    let half = |model| reply(model, "half", &[], "content_filter");
    let cut = || reply(RESPONSES, "half", &[("broken", PARTIAL)], "content_filter");
    let gemini = |candidate: Value| format!("data: {}\n\n", json!({"candidates":[candidate]}));
    let blocked = gemini(json!({"content":{"parts":[{"text":"half"}],"role":"model"},
        "finishReason":"SAFETY"}));
    let empty = gemini(json!({"finishReason":"SAFETY"}));
    let pondered = sse_events(&[
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs","output_index":0,
            "summary_index":0,"delta":"pondering"}),
        json!({"type":"response.incomplete","response":{"id":"fixture","status":"incomplete",
            "model":"gpt-5.6","incomplete_details":{"reason":"content_filter"}}}),
    ]);
    for (model, mut replies, kept, why) in [
        (RESPONSES, vec![half(RESPONSES)], 1, "text"),
        (CHAT, vec![half(CHAT)], 1, "text"),
        (GEMINI, vec![blocked], 1, "text"),
        (GEMINI, vec![empty], 0, "nothing"),
        (RESPONSES, vec![pondered], 0, "only reasoning"),
        (RESPONSES, vec![cut(), cut()], 2, "a cut call twice"),
    ] {
        let requests = replies.len();
        replies.push(reply(model, "never asked", &[], "completed"));
        let turn = hooked_turn(model, replies).await;
        turn.outcome.unwrap();
        let case = format!("{model} {why}");
        assert_eq!(turn.posts, Vec::<Value>::new(), "{case}");
        assert_eq!(turn.requests.len(), requests, "{case}");
        let rows = history(&turn.state.pool, &turn.agent.id).await;
        let notice = &rows.last().unwrap().1;
        assert!(notice.contains("content filter"), "{case}: {rows:?}");
        let said: Vec<_> = rows
            .iter()
            .filter(|(role, _)| role == "Assistant")
            .collect();
        assert_eq!(said.len(), kept, "{case}: {rows:?}");
        assert!(
            said.iter().all(|(_, text)| text == "half"),
            "{case}: {rows:?}"
        );
    }
}
