//! A connection that subscribes while a real turn is streaming.

use crate::common::{
    create_test_agent, create_test_message, run_turn, test_config, test_executor, SseClient, Tap,
};
use crate::support::app_as;
use axum::body::{Body, Bytes};
use axum::response::IntoResponse;
use axum::{routing::post, Router};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

const MODEL: &str = "openai::gpt-4o";

fn delta(delta: Value, finish: Option<&str>) -> Result<Bytes, Infallible> {
    let chunk = json!({"id": "held", "object": "chat.completion.chunk", "model": "gpt-4o",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    Ok(format!("data: {chunk}\n\n").into())
}

#[tokio::test]
async fn the_snapshot_and_later_chunks_equal_the_final_row_exactly() {
    let (provider, held) = mpsc::unbounded_channel();
    let held = Arc::new(Mutex::new(Some(held)));
    let reply = move || async move {
        let stream = held.lock().unwrap().take().expect("one provider request");
        let body = Body::from_stream(UnboundedReceiverStream::new(stream));
        ([("content-type", "text/event-stream")], body).into_response()
    };
    let app = Router::new().route("/chat/completions", post(reply));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let (api, state) = app_as(test_config(), "late reader").await;
    let agent = create_test_agent(&state.pool, "streaming", None).await;
    create_test_message(&state.pool, &agent.id, "write a long reply").await;
    let ctx = test_executor(&state, MODEL, &endpoint);
    let mut early = Tap::new(&state.events, &[&agent.id]);
    let mut late = SseClient::open(&api).await;
    let turn = {
        let agent = agent.clone();
        tokio::spawn(async move { run_turn(&ctx, &agent).await })
    };

    let flushed = "é".repeat(60);
    provider
        .send(delta(json!({"content": flushed}), None))
        .unwrap();
    while early.next().await["type"] != "agent_stream_chunk" {}
    // Below the batching threshold: still inside the executor.
    provider
        .send(delta(json!({"content": " tail"}), None))
        .unwrap();
    late.subscribe(&[&agent.id]).await.ok();
    let snapshot = late.next_named("agent.stream_snapshot").await;
    assert_eq!(snapshot["content"], flushed);
    assert_eq!(snapshot["reasoning"], "");

    provider
        .send(delta(json!({"content": " and more"}), None))
        .unwrap();
    provider.send(delta(json!({}), Some("stop"))).unwrap();
    provider.send(Ok("data: [DONE]\n\n".into())).unwrap();
    drop(provider);
    turn.await.unwrap();

    let mut text = flushed.clone();
    let row = loop {
        let (name, event) = late.next_frame().await;
        match name.as_str() {
            "agent.stream_chunk" => text += event["content"].as_str().unwrap(),
            "agent.history_updated" => break event["entry"].clone(),
            _ => {}
        }
    };
    assert_eq!(text, format!("{flushed} tail and more"));
    assert_eq!(row["role"], "Assistant");
    assert_eq!(row["content"], json!([{"Text": text}]));
    late.subscribe(&[]).await.ok();
    late.subscribe(&[&agent.id]).await.ok();
    let settled = late.next_named("agent.stream_snapshot").await;
    assert_eq!(settled["content"], "", "the finished reply is history only");
}
