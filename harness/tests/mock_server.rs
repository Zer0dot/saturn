//! Drives the mock provider over a real socket — the wire shape is the whole
//! contract with genai, so in-process assertions on `openai.rs` alone would
//! miss routing, content types, and recording.

use std::sync::Arc;

use saturn_harness::mock::{router, MockState};
use saturn_harness::script::Script;
use serde_json::{json, Value};

async fn serve(script: &str) -> (String, Arc<MockState>) {
    let state = Arc::new(MockState::new(Script::parse(script).unwrap(), None).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (base, state)
}

async fn chat(base: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn user(text: &str) -> Value {
    json!({ "model": "mock", "messages": [{ "role": "user", "content": text }] })
}

#[tokio::test]
async fn streaming_request_gets_event_stream_frames_ending_in_done() {
    let (base, _) = serve(
        r#"[[turn]]
text = "hello there""#,
    )
    .await;
    let mut body = user("hi");
    body["stream"] = json!(true);
    let resp = chat(&base, body).await;

    assert_eq!(resp.status(), 200);
    let ctype = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ctype.starts_with("text/event-stream"), "got {ctype}");
    let text = resp.text().await.unwrap();
    assert!(text.contains(r#""content":"hello there""#));
    assert!(text.trim_end().ends_with("data: [DONE]"));
}

/// genai keeps only the first entry of a `tool_calls` delta on a chunk with
/// no finish_reason, so parallel calls must arrive one per chunk or the rest
/// are silently dropped before Saturn ever sees them.
#[tokio::test]
async fn parallel_tool_calls_arrive_one_per_chunk_over_the_wire() {
    let (base, _) = serve(
        r#"
        [[turn]]
        [[turn.tool_calls]]
        name = "bash"
        arguments = '{"command":"ls"}'
        [[turn.tool_calls]]
        name = "read_file"
        arguments = '{"path":"a"}'
        "#,
    )
    .await;
    let mut body = user("go");
    body["stream"] = json!(true);
    let text = chat(&base, body).await.text().await.unwrap();

    let deltas: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|l| *l != "[DONE]")
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|v: &Value| v["choices"][0]["delta"].get("tool_calls").is_some())
        .collect();

    assert_eq!(deltas.len(), 2, "one chunk per call");
    for d in &deltas {
        assert_eq!(
            d["choices"][0]["delta"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(d["choices"][0]["finish_reason"].is_null());
    }
    assert_eq!(
        deltas[0]["choices"][0]["delta"]["tool_calls"][0]["index"],
        0
    );
    assert_eq!(
        deltas[1]["choices"][0]["delta"]["tool_calls"][0]["index"],
        1
    );
    assert_eq!(
        deltas[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );
}

#[tokio::test]
async fn non_streaming_request_gets_a_plain_completion() {
    let (base, _) = serve(
        r#"[[turn]]
text = "one shot""#,
    )
    .await;
    let body: Value = chat(&base, user("hi")).await.json().await.unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "one shot");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
}

#[tokio::test]
async fn script_guards_route_by_message_across_separate_requests() {
    let (base, _) = serve(
        r#"
        [[turn]]
        match_user = "deploy"
        text = "deploying"
        [[turn]]
        match_user = "hello"
        text = "hi"
        "#,
    )
    .await;
    let first: Value = chat(&base, user("say hello")).await.json().await.unwrap();
    assert_eq!(first["choices"][0]["message"]["content"], "hi");
    let second: Value = chat(&base, user("now deploy")).await.json().await.unwrap();
    assert_eq!(second["choices"][0]["message"]["content"], "deploying");
}

#[tokio::test]
async fn requests_are_recorded_and_summarised_without_the_message_bodies() {
    let (base, _) = serve("").await;
    chat(&base, user("first question")).await;
    chat(&base, user("second question")).await;

    let summary: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = summary.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["n"], 1);
    assert_eq!(rows[0]["last_user"], "first question");
    assert_eq!(rows[0]["message_count"], 1);
    assert!(
        rows[0].get("request").is_none(),
        "summary must stay skimmable"
    );

    // Both spellings work: a 400 on a debugging endpoint is pure friction.
    for spelling in ["?full=1", "?full=true"] {
        let full: Value = reqwest::get(format!("{base}/__requests{spelling}"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            full[1]["request"]["messages"][0]["content"],
            "second question"
        );
    }
}

/// The record keeps the body verbatim: tool schemas and provider-specific
/// params are exactly the prompt-assembly bugs it exists to catch.
#[tokio::test]
async fn the_full_record_preserves_fields_the_parser_ignores() {
    let (base, _) = serve("").await;
    chat(
        &base,
        json!({
            "model": "mock",
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": [{ "type": "function",
                        "function": { "name": "bash", "parameters": { "x": 1 } } }],
            "reasoning_effort": "high",
            "extra_body": { "thinking": { "type": "enabled" } },
        }),
    )
    .await;

    let full: Value = reqwest::get(format!("{base}/__requests?full=1"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let req = &full[0]["request"];
    assert_eq!(req["reasoning_effort"], "high");
    assert_eq!(req["extra_body"]["thinking"]["type"], "enabled");
    assert_eq!(req["tools"][0]["function"]["parameters"]["x"], 1);
    assert_eq!(full[0]["tools"][0], "bash");
}

#[tokio::test]
async fn a_body_past_axums_default_cap_is_still_served() {
    let (base, _) = serve("").await;
    // axum defaults to 2MB; a real canvas history blows past it.
    let resp = chat(&base, user(&"x".repeat(3 * 1024 * 1024))).await;
    assert_eq!(resp.status(), 200);
}

/// Concurrent agents share one recorder; `n`, vector order, and the JSONL
/// file must agree, and no line may be torn by an interleaved write.
#[tokio::test]
async fn concurrent_requests_produce_ordered_intact_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let state = Arc::new(MockState::new(Script::parse("").unwrap(), Some(path.clone())).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await });

    const N: usize = 64;
    let mut tasks = Vec::new();
    for i in 0..N {
        let base = base.clone();
        tasks.push(tokio::spawn(async move {
            chat(&base, user(&format!("q{i}"))).await;
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), N);
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r["n"], i + 1, "n must match position");
    }

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), N, "one line per request, none torn");
    for (i, l) in lines.iter().enumerate() {
        let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("line {i}: {e}"));
        assert_eq!(v["n"], i + 1);
    }
}

#[tokio::test]
async fn an_unwritable_record_path_fails_loudly_instead_of_dropping_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-such-dir").join("requests.jsonl");
    assert!(MockState::new(Script::parse("").unwrap(), Some(path)).is_err());
}

/// `n` restarts at 1 each process, so a reused record file must be truncated
/// — appending would interleave two numberings in one JSONL.
#[tokio::test]
async fn reopening_a_record_file_truncates_the_previous_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    std::fs::write(&path, "{\"n\":1,\"stale\":true}\n").unwrap();

    let state = Arc::new(MockState::new(Script::parse("").unwrap(), Some(path.clone())).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    chat(&base, user("fresh")).await;

    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 1, "stale run must be gone");
    assert!(!text.contains("stale"));
}

#[tokio::test]
async fn reset_truncates_the_record_file_and_restarts_numbering() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.jsonl");
    let state = Arc::new(MockState::new(Script::parse("").unwrap(), Some(path.clone())).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });

    chat(&base, user("one")).await;
    chat(&base, user("two")).await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/__reset"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

    chat(&base, user("after")).await;
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 1);
    let v: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(v["n"], 1, "numbering restarts with the file");
}

/// Bodies are unbounded, so the in-memory listing has to stop growing —
/// and the summary fields must not re-inline a megabyte-sized prompt.
#[tokio::test]
async fn the_listing_is_bounded_in_both_count_and_per_record_size() {
    let (base, _) = serve("").await;
    let big = "x".repeat(200_000);
    for _ in 0..3 {
        chat(&base, user(&big)).await;
    }
    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for r in rows.as_array().unwrap() {
        let n = r["last_user"].as_str().unwrap().chars().count();
        assert!(n <= 2001, "summary re-inlined the body: {n} chars");
    }
    // The verbatim body is still there when explicitly asked for.
    let full: Value = reqwest::get(format!("{base}/__requests?full=1"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        full[0]["request"]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .len(),
        big.len()
    );
}

/// The count cap must evict oldest-first while `n` keeps counting, so a
/// caller can still see that earlier records were dropped.
#[tokio::test]
async fn the_listing_evicts_oldest_first_and_n_keeps_counting() {
    let (base, _) = serve("").await;
    for i in 0..205 {
        chat(&base, user(&format!("q{i}"))).await;
    }
    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 200, "count cap holds");
    assert_eq!(rows[0]["n"], 6, "oldest five evicted, numbering unbroken");
    assert_eq!(rows[199]["n"], 205);
}

/// Every record is retained in full, so a few multi-megabyte prompts must not
/// pin hundreds of megabytes just because the count cap is not reached.
#[tokio::test]
async fn a_large_body_run_is_bounded_by_bytes_not_just_count() {
    let (base, _) = serve("").await;
    let big = "x".repeat(4 * 1024 * 1024);
    for _ in 0..12 {
        chat(&base, user(&big)).await;
    }
    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let kept = rows.as_array().unwrap().len();
    assert!(kept < 12, "byte budget must evict; kept {kept}/12");
    assert!(kept >= 1, "the newest record always survives");
}

/// Scripted failures are what make retry/backoff/`reconnecting`/`errored`
/// reachable; the status has to survive to the wire on both paths.
#[tokio::test]
async fn a_scripted_status_fails_the_request_streaming_or_not() {
    for stream in [false, true] {
        let (base, _) = serve("[[turn]]\nstatus = 429\nrepeat = true").await;
        let mut body = user("go");
        body["stream"] = json!(stream);
        let resp = chat(&base, body).await;

        assert_eq!(resp.status(), 429, "stream={stream}");
        // An error never opens a stream, even when one was requested.
        let ctype = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(ctype.starts_with("application/json"), "got {ctype}");
        let v: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        assert_eq!(v["error"]["type"], "scripted_error");
    }
}

#[tokio::test]
async fn a_failed_request_is_still_recorded() {
    let (base, _) = serve("[[turn]]\nstatus = 500").await;
    chat(&base, user("boom")).await;
    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "a failure must not vanish from the record");
    assert_eq!(rows[0]["last_user"], "boom");
    assert_eq!(rows[0]["outcome"]["error"]["status"], 500);
}

/// The success arm's shape is what `render::request_summary` reads. Renaming
/// a field here blanks every `saturnctl requests` line, and the renderer's
/// own tests use hand-written fixtures that would not notice.
#[tokio::test]
async fn a_successful_record_keeps_the_shape_the_renderer_reads() {
    let (base, _) = serve(
        r#"
        [[turn]]
        text = "answered"
        [[turn.tool_calls]]
        name = "bash"
        arguments = '{}'
        "#,
    )
    .await;
    chat(&base, user("go")).await;

    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reply = &rows[0]["outcome"]["reply"];
    assert_eq!(reply["text"], "answered");
    assert_eq!(reply["tool_calls"][0]["name"], "bash");

    // The renderer must actually read this record, not a fixture shaped like it.
    let summary = saturn_harness::render::request_summary(rows.as_array().unwrap());
    assert!(summary.contains("say=answered →bash"), "got {summary}");
}

#[tokio::test]
async fn call_ids_are_unique_across_turns() {
    let (base, _) = serve(
        r#"
        [[turn]]
        repeat = true
        [[turn.tool_calls]]
        name = "bash"
        arguments = '{}'
        "#,
    )
    .await;
    let first: Value = chat(&base, user("go")).await.json().await.unwrap();
    let second: Value = chat(&base, user("go")).await.json().await.unwrap();
    let id_of = |v: &Value| {
        v["choices"][0]["message"]["tool_calls"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_ne!(id_of(&first), id_of(&second));
}

#[tokio::test]
async fn reset_replays_the_script_and_clears_the_recording() {
    let (base, _) = serve(
        r#"[[turn]]
text = "only once""#,
    )
    .await;
    let first: Value = chat(&base, user("go")).await.json().await.unwrap();
    assert_eq!(first["choices"][0]["message"]["content"], "only once");
    let exhausted: Value = chat(&base, user("go")).await.json().await.unwrap();
    assert_eq!(exhausted["choices"][0]["message"]["content"], "Done.");

    reqwest::Client::new()
        .post(format!("{base}/__reset"))
        .send()
        .await
        .unwrap();

    let replayed: Value = chat(&base, user("go")).await.json().await.unwrap();
    assert_eq!(replayed["choices"][0]["message"]["content"], "only once");
    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        rows.as_array().unwrap().len(),
        1,
        "reset drops prior records"
    );
}

#[tokio::test]
async fn models_endpoint_lists_the_mock_so_discovery_probes_do_not_fail() {
    let (base, _) = serve("").await;
    let body: Value = reqwest::get(format!("{base}/v1/models"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["data"][0]["id"], "mock");
}

/// "The runtime sent something unreadable" is the case the recorder matters
/// most for; returning 400 without recording leaves `requests` empty.
#[tokio::test]
async fn a_rejected_request_is_still_recorded() {
    let (base, _) = serve("").await;
    // Valid JSON, wrong shape — what a genai bump would actually produce.
    chat(
        &base,
        json!({ "model": "mock", "messages": "not-an-array" }),
    )
    .await;

    let rows: Value = reqwest::get(format!("{base}/__requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "a rejected request must not vanish");
    assert!(rows[0]["rejected"].is_string(), "got {:?}", rows[0]);
    assert!(rows[0]["request_raw"]
        .as_str()
        .is_some_and(|s| s.contains("not-an-array")));
}

#[tokio::test]
async fn a_malformed_body_is_a_400_not_a_panic() {
    let (base, _) = serve("").await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}
