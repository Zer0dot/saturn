//! Provider request bodies of a multi-round turn, pinned byte for byte.
use super::super::ExecutorContext;
use crate::db::{self, MessageSender};
use genai::chat::{ChatMessage, ContentPart, MessageContent};
use serde_json::{json, Value};
use sha2::Digest;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn block(index: usize, start: Value, deltas: &[Value]) -> Vec<Value> {
    let mut events =
        vec![json!({"type":"content_block_start","index":index,"content_block":start})];
    for delta in deltas {
        events.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
    }
    events.push(json!({"type":"content_block_stop","index":index}));
    events
}

fn round(blocks: Vec<Vec<Value>>, stop: &str) -> String {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg","type":"message",
        "role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,
        "usage":{"input_tokens":9000,"output_tokens":1}}}),
    ];
    events.extend(blocks.into_iter().flatten());
    events.push(
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},
        "usage":{"output_tokens":5}}),
    );
    events.push(json!({"type":"message_stop"}));
    sse(&events)
}

fn tool_use(index: usize, id: &str, input: &str) -> Vec<Value> {
    block(
        index,
        json!({"type":"tool_use","id":id,"name":"nonexistent_tool","input":{}}),
        &[json!({"type":"input_json_delta","partial_json":input})],
    )
}

fn text(index: usize, text: &str) -> Vec<Value> {
    block(
        index,
        json!({"type":"text","text":""}),
        &[json!({"type":"text_delta","text":text})],
    )
}

fn rounds() -> Vec<String> {
    let thinking = block(
        0,
        json!({"type":"thinking","thinking":"","signature":""}),
        &[
            json!({"type":"thinking_delta","thinking":"Plan the lookup."}),
            json!({"type":"signature_delta","signature":"sig-round-one"}),
        ],
    );
    vec![
        round(
            vec![
                thinking,
                text(1, "Looking."),
                tool_use(2, "toolu_1", r#"{"q":"a"}"#),
            ],
            "tool_use",
        ),
        round(
            vec![
                tool_use(0, "toolu_2", r#"{"q":"雪 \"quoted\""}"#),
                tool_use(1, "toolu_3", r#"{"q":"c"}"#),
            ],
            "tool_use",
        ),
        round(vec![text(0, "All done.")], "end_turn"),
    ]
}

/// Request body without the tool catalog or this run's clock.
fn normalized(body: &[u8]) -> String {
    use chrono::TimeZone;
    let mut body: Value = serde_json::from_slice(body).unwrap();
    body.as_object_mut().unwrap().remove("tools");
    let stamp = chrono::Local
        .timestamp_opt(0, 0)
        .unwrap()
        .format("[%Y-%m-%d %H:%M:%S]")
        .to_string();
    body.to_string().replace(&stamp, "[stamp]")
}

#[tokio::test]
async fn multi_round_provider_requests_stay_byte_identical() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let agent = db::create_agent(&pool, db::NewAgent::new("Pinned"))
        .await
        .unwrap();
    for message in [
        ChatMessage::user("earlier question ".repeat(400)),
        ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::ReasoningContent("foreign reasoning".into()),
            ContentPart::Text("earlier answer".into()),
        ])),
    ] {
        db::append_history_message(&pool, &agent.id, &message, None, None)
            .await
            .unwrap();
    }
    db::create_message(
        &pool,
        db::NewMessage::new(&MessageSender::System, &agent.id, "run the lookups"),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE messages SET created_at = 0")
        .execute(&pool)
        .await
        .unwrap();
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, |_, _, _| String::new())
        .await
        .unwrap()
        .unwrap();

    let mut executor = ExecutorContext::for_tests(pool.clone(), crate::Config::default());
    let (tx, rx) = tokio::sync::watch::channel(None);
    crate::interrupt::install_turn_channel(&executor.interrupt_map, &agent.id, tx);
    let server = MockServer::start().await;
    let served = Arc::new(AtomicUsize::new(0));
    let snapshot = Arc::new(Mutex::new(None));
    let bodies = rounds();
    let (counter, seen) = (served.clone(), snapshot.clone());
    let (map, agent_id) = (executor.interrupt_map.clone(), agent.id.clone());
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |_: &Request| {
            let index = counter.fetch_add(1, Ordering::SeqCst);
            if index == 2 {
                *seen.lock().unwrap() = crate::ask_snapshot::capture(&map, &agent_id);
            }
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(bodies[index].clone())
        })
        .mount(&server)
        .await;
    let url = format!("{}/v1/messages", server.uri());
    executor.model = Arc::new("claude-sonnet-4-6".into());
    executor.client = genai::Client::builder()
        .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.auth = genai::resolver::AuthData::RequestOverride {
                    url: url.clone(),
                    headers: genai::Headers::from(("x-api-key".to_string(), "k".to_string())),
                };
                Ok(target)
            },
        ))
        .build()
        .unwrap();
    executor.provider_keys.write().unwrap().set(
        crate::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    executor.execute_claimed(agent, rx, claim).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<String> = requests.iter().map(|r| normalized(&r.body)).collect();
    let digests: Vec<String> = bodies
        .iter()
        .map(|body| hex::encode(sha2::Sha256::digest(body)))
        .collect();
    assert_eq!(digests, PINNED, "{bodies:#?}");
    // The Ask view before round 3 holds both finished rounds exactly once.
    let snapshot = serde_json::to_string(&snapshot.lock().unwrap().take().unwrap()).unwrap();
    let copies = ["Looking.", "toolu_1", "toolu_2", "toolu_3"].map(|n| snapshot.matches(n).count());
    assert_eq!(copies, [1, 2, 2, 2], "{snapshot}");
}

/// Digests of the normalized bodies; a mismatch means providers get new bytes.
const PINNED: [&str; 3] = [
    "4e421569a86f5a5505fc5222188e638e33a9b24e7527a35d2f1de683043de9cc",
    "96b561f60f8ff398d2ae8db600c4a0870560a3a450d3700a7351aaf5f365b075",
    "9d69a6be95eb5b9dd10a68a045da588ed210bae1d71e1151bc960c0e0dd1b1db",
];
