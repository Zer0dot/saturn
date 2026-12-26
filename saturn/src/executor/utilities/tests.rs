use super::*;
use crate::context;
use crate::prefix::media::{MediaNote, SCHEME};
use crate::provider_keys::ProviderName;
use crate::reasoning;
use crate::test_support;
use genai::chat::{ReasoningEffort, ToolResponse};
use serde_json::json;

fn mock_client(server: &wiremock::MockServer) -> genai::Client {
    let endpoint = format!("{}/", server.uri());
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        },
    );
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds")
}

#[test]
fn effort_dialects_by_provider_and_model() {
    let moonshot = Some(ProviderName::Moonshot);
    let opus = "claude-opus-4-8";
    for (effort, provider, supports_disable, model) in [
        ("off", moonshot, false, "kimi-k2.7-code"), // 400s on `disabled`
        ("off", Some(ProviderName::OpenAI), true, opus),
        ("off", Some(ProviderName::Anthropic), true, opus),
        ("off", None, true, opus),
        ("", moonshot, true, "kimi-k2.6"), // unset is not off
    ] {
        let opts = provider_chat_options(effort, provider, supports_disable, model);
        let case = format!("{provider:?} {model} {effort:?}");
        assert!(opts.extra_body.is_none(), "{case}");
        assert!(opts.reasoning_effort.is_none(), "{case}");
    }
    let kimi_off = provider_chat_options("off", moonshot, true, "kimi-k2.6");
    assert_eq!(
        kimi_off.extra_body,
        Some(json!({"thinking": {"type": "disabled"}})),
        "Moonshot thinks by default; explicit off must send the disable dialect"
    );
    assert!(kimi_off.reasoning_effort.is_none());
    for (provider, supports_disable, model) in [
        (moonshot, true, "kimi-k2.6"),
        (None, false, "claude-sonnet-4-6"),
        (None, false, opus),
    ] {
        let opts = provider_chat_options("high", provider, supports_disable, model);
        assert!(opts.extra_body.is_none(), "{model} must not be shimmed");
        assert!(
            matches!(opts.reasoning_effort, Some(ReasoningEffort::High)),
            "{model}"
        );
    }
}

#[test]
fn off_disables_reasoning_only_for_openrouter_openai_wire_models() {
    let router = Some("https://openrouter.ai/api/v1/");
    let glm = "openai::z-ai/glm-5.3-flash";
    let shaped = |effort: &str, model: &str, endpoint: Option<&str>| {
        let base = provider_chat_options(effort, Some(ProviderName::OpenAI), true, model);
        with_openrouter_reasoning_off(base, effort, model, endpoint).extra_body
    };
    assert_eq!(
        shaped("off", glm, router),
        Some(json!({"reasoning": {"effort": "none"}}))
    );
    assert_eq!(shaped("high", glm, router), None);
    for endpoint in [
        None,
        Some("https://api.openai.com/v1/"),
        Some("https://api.together.xyz/v1/"),
        Some("https://openrouter.ai.evil.example/v1/"),
    ] {
        assert_eq!(shaped("off", "gpt-4o", endpoint), None, "{endpoint:?}");
        assert_eq!(shaped("off", glm, endpoint), None, "{endpoint:?}");
    }
    assert_eq!(shaped("off", "openai_resp::gpt-5", router), None);
}

#[test]
fn xhigh_and_max_are_retained_only_for_extended_effort_adapters() {
    for (effort, expected) in [
        ("xhigh", ReasoningEffort::XHigh),
        ("max", ReasoningEffort::Max),
    ] {
        let codex = provider_chat_options(
            effort,
            Some(ProviderName::OpenAI),
            false,
            "openai_resp::gpt-5.5",
        );
        assert_eq!(
            codex
                .reasoning_effort
                .as_ref()
                .map(ReasoningEffort::variant_name),
            Some(expected.variant_name()),
            "Codex must retain {effort}"
        );
        for model in ["kimi-k3", "openai::kimi-k3"] {
            let kimi = provider_chat_options(effort, Some(ProviderName::Moonshot), true, model);
            assert!(
                matches!(kimi.reasoning_effort, Some(ReasoningEffort::High)),
                "{effort} must clamp to high for {model}"
            );
        }
    }
    let opus = provider_chat_options("xhigh", None, false, "claude-opus-4-8");
    assert!(matches!(
        opus.reasoning_effort,
        Some(ReasoningEffort::XHigh)
    ));
    let fable = provider_chat_options("max", None, false, "claude-fable-5");
    assert_eq!(
        fable.extra_body.as_ref().unwrap()["output_config"]["effort"],
        "max"
    );
    assert!(fable.reasoning_effort.is_none());
}

#[tokio::test]
async fn codex_wire_request_carries_extended_reasoning_effort() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_1",
            "status": "completed",
            "model": "gpt-5.5",
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "ok"}],
            }],
        })))
        .mount(&server)
        .await;
    let client = mock_client(&server);
    let model = "openai_resp::gpt-5.5";
    for effort in ["xhigh", "max"] {
        let opts = provider_chat_options(effort, Some(ProviderName::OpenAI), false, model);
        client
            .exec_chat(
                model,
                genai::chat::ChatRequest::from_user("hi"),
                Some(&opts),
            )
            .await
            .expect("mock Codex request should succeed");
    }

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    for (request, effort) in received.iter().zip(["xhigh", "max"]) {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], "gpt-5.5");
        assert_eq!(body["reasoning"]["effort"], effort);
        assert_eq!(body["reasoning"]["summary"], "detailed");
    }
}

#[test]
fn shim_models_send_adaptive_bodies_and_the_fallback_beta_header_together() {
    for (effort, model, output_effort, fallback) in [
        ("high", "claude-fable-5", Some("high"), true),
        ("high", "claude-opus-5", Some("high"), true),
        ("medium", "claude-sonnet-5", Some("medium"), false),
        ("off", "claude-fable-5", None, true),
    ] {
        let mut body = json!({"thinking": {"type": "adaptive", "display": "summarized"}});
        if let Some(output_effort) = output_effort {
            body["output_config"] = json!({ "effort": output_effort });
        }
        if fallback {
            body["fallbacks"] = json!([{"model": "claude-opus-4-8"}]);
        }
        let header = fallback.then(|| json!({"anthropic-beta": "server-side-fallback-2026-06-01"}));
        let opts = provider_chat_options(effort, None, false, model);
        assert_eq!(opts.extra_body, Some(body), "{model} {effort}");
        let headers = opts
            .extra_headers
            .as_ref()
            .map(|h| serde_json::to_value(h).unwrap());
        assert_eq!(headers, header, "{model}: header rides with `fallbacks`");
        assert!(opts.reasoning_effort.is_none(), "{model} {effort}");
    }
}

#[tokio::test]
async fn anthropic_wire_request_carries_fallbacks_and_beta_header() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "model": "claude-fable-5",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1},
        })))
        .mount(&server)
        .await;
    let opts = provider_chat_options("high", None, false, "claude-fable-5");
    let req = genai::chat::ChatRequest::new(vec![ChatMessage::user("hi")]);
    mock_client(&server)
        .exec_chat("claude-fable-5", req, Some(&opts))
        .await
        .expect("mock chat should succeed");

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let r = &received[0];
    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        body["fallbacks"],
        json!([{"model": "claude-opus-4-8"}]),
        "fallbacks must reach the wire, got body: {body}"
    );
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(
        r.headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok()),
        Some("server-side-fallback-2026-06-01"),
        "beta header must ride the same request as the fallbacks param"
    );
}

#[test]
fn stop_reason_classifiers() {
    // StopReason's PartialEq compares discriminants only: match the raw string.
    assert!(is_refusal_stop(Some(&StopReason::from(
        "refusal".to_string()
    ))));
    for other in [
        StopReason::Other("failed".into()),
        StopReason::Completed("end_turn".into()),
        StopReason::ContentFilter("content_filter".into()),
    ] {
        assert!(!is_refusal_stop(Some(&other)), "{other:?}");
    }
    assert!(!is_refusal_stop(None));

    for raw in ["max_tokens", "MAX_TOKENS", "length", "max_output_tokens"] {
        assert!(
            is_truncated_stop(Some(&StopReason::from(raw.to_string()))),
            "`{raw}` is a provider spelling of the output ceiling"
        );
    }
    assert!(!is_truncated_stop(Some(&StopReason::Completed(
        "end_turn".into()
    ))));
    assert!(!is_truncated_stop(Some(&StopReason::ToolCall(
        "tool_use".into()
    ))));
    assert!(!is_truncated_stop(None));
}

#[test]
fn only_whole_or_absent_tool_arguments_may_run() {
    let ls = json!({"command": "ls"});
    for (args, finished, expected, runs) in [
        (ls.clone(), false, &ls, true),
        (json!(ls.to_string()), false, &ls, true),
        (json!(ls.to_string()), true, &ls, true),
        (json!("{\"command\":\"l"), false, &json!({}), false),
        (json!("{\"command\":\"l"), true, &json!({}), false),
        (json!([ls]), true, &json!({}), false),
        (json!("7"), true, &json!({}), false),
        (json!(""), true, &json!({}), true),
        (json!(null), true, &json!({}), true),
        (json!(""), false, &json!({}), false),
        (json!(null), false, &json!({}), false),
    ] {
        let case = format!("{args} finished={finished}");
        let stop = finished.then(|| StopReason::Completed("stop".into()));
        let call = |id: &str, fn_arguments| ToolCall {
            call_id: id.into(),
            fn_name: "bash".into(),
            fn_arguments,
            thought_signatures: None,
        };
        let mut calls = vec![call("whole", ls.clone()), call("probed", args.clone())];
        let parts = calls.iter().cloned().map(ContentPart::ToolCall);
        let mut msg = ChatMessage::assistant(MessageContent::from_parts(parts.collect::<Vec<_>>()));
        let stubbed = stub_cut_off_tool_calls(&mut msg, &mut calls, stop.as_ref());
        assert_eq!(stubbed.get("probed"), (!runs).then_some(&args), "{case}");
        assert!(!stubbed.contains_key("whole"), "{case}");
        let stored = msg.content.tool_calls();
        for (index, expected) in [&ls, expected].into_iter().enumerate() {
            assert_eq!(&calls[index].fn_arguments, expected, "{case}");
            assert_eq!(&stored[index].fn_arguments, expected, "{case}");
        }
    }
}

#[test]
fn a_cut_reply_runs_every_whole_call_but_the_one_it_ended_in() {
    let ls = json!({"command": "ls"});
    let part = |data| ContentPart::from_custom(data, None);
    let marker = || part(json!({"type":reasoning::PROVENANCE}));
    let thought = || ContentPart::ReasoningContent("so".into());
    for (reason, status, after, runs) in [
        (
            StopReason::MaxTokens("length".into()),
            "incomplete",
            vec![],
            false,
        ),
        (
            StopReason::ContentFilter("filter".into()),
            "incomplete",
            vec![thought(), marker()],
            false,
        ),
        (
            StopReason::MaxTokens("length".into()),
            "completed",
            vec![marker()],
            true,
        ),
        (
            StopReason::MaxTokens("length".into()),
            "incomplete",
            vec!["done".into(), marker()],
            true,
        ),
        (
            StopReason::ToolCall("tool_calls".into()),
            "incomplete",
            vec![marker()],
            true,
        ),
    ] {
        let case = format!("{reason:?} {status} {}", after.len());
        let item = |id: &str| {
            let call = ToolCall {
                call_id: id.into(),
                fn_name: "bash".into(),
                fn_arguments: ls.clone(),
                thought_signatures: None,
            };
            let item = json!({"type":"function_call", "call_id":id, "status":status,
                "arguments":ls.to_string()});
            let header = part(json!({"type":"openai_resp_item", "item":item}));
            [header, ContentPart::ToolCall(call)]
        };
        let parts = [item("first"), item("last")]
            .concat()
            .into_iter()
            .chain(after);
        let mut msg = ChatMessage::assistant(MessageContent::from_parts(parts.collect::<Vec<_>>()));
        let mut calls: Vec<_> = msg.content.tool_calls().into_iter().cloned().collect();
        let stubbed = stub_cut_off_tool_calls(&mut msg, &mut calls, Some(&reason));
        let ids: Vec<_> = stubbed.keys().map(String::as_str).collect();
        assert_eq!(ids, if runs { vec![] } else { vec!["last"] }, "{case}");
        let args = if runs { &ls } else { &json!({}) };
        assert_eq!(&calls[1].fn_arguments, args, "{case}");
        assert_eq!(&msg.content.tool_calls()[1].fn_arguments, args, "{case}");
        let header = json!(msg.content.parts()[2]);
        assert_eq!(
            header["Custom"]["data"]["item"].get("arguments").is_some(),
            runs,
            "{case}"
        );
    }
}

#[test]
fn truncation_notice_is_a_user_row_not_the_models_voice() {
    let notice = truncation_notice();
    assert_eq!(notice.role, genai::chat::ChatRole::User);
    let text: String = notice
        .content
        .parts()
        .iter()
        .filter_map(|p| p.as_text())
        .collect();
    assert!(text.contains("cut off"), "notice must say what happened");
}

#[test]
fn a_conversation_awaits_a_reply_to_anything_but_a_reply_or_a_notice() {
    let system = ChatMessage::system;
    let user = ChatMessage::user;
    let result = || ChatMessage::from(genai::chat::ToolResponse::new("call", "result"));
    let reply = ChatMessage::assistant;
    for (rows, awaits) in [
        (vec![], false),
        (vec![user("question")], true),
        (vec![user("question"), reply("answer")], false),
        (vec![reply("a call"), result()], true),
        (vec![user("question"), system("renamed")], true),
        (vec![reply("summary"), system("renamed")], false),
        (vec![reply("summary"), system(CONTINUE_PROMPT)], true),
        (
            vec![reply("summary"), system(CONTINUE_PROMPT), system("renamed")],
            true,
        ),
        (
            vec![reply("summary"), system(CONTINUE_PROMPT), reply("answer")],
            false,
        ),
    ] {
        assert_eq!(awaits_reply(&rows), awaits, "{rows:?}");
    }
}

/// Only then may a compaction leave the model without anything to answer.
#[tokio::test]
async fn a_turn_answers_the_queued_messages_its_history_holds() {
    let pool = crate::test_support::pool().await;
    let parent = crate::test_support::agent(&pool, "parent").await.id;
    let executor = ExecutorContext::for_tests(pool.clone(), Default::default());
    let deliver = |id: String| {
        let pool = &pool;
        async move {
            let sender = db::MessageSender::System;
            let message = db::NewMessage::new(&sender, &id, "question");
            db::create_message(pool, message).await.unwrap().id
        }
    };
    let first = deliver(parent.clone()).await;
    let answering = |id: &str| {
        let (executor, id) = (&executor, id.to_string());
        async move { executor.answering(&id).await.unwrap() }
    };
    assert!(
        answering(&parent).await.is_empty(),
        "the turn has yet to add it"
    );
    let row = ChatMessage::user("question");
    let asked = db::append_history_message(&pool, &parent, &row, Some(&first), None);
    let seq = asked.await.unwrap().seq;
    let queued = deliver(parent.clone()).await;
    assert_eq!(answering(&parent).await, [first.as_str()]);
    let answer = ChatMessage::assistant("answer");
    db::append_history_message(&pool, &parent, &answer, None, Some("self"))
        .await
        .unwrap();
    assert!(
        answering(&parent).await.is_empty(),
        "a turn that died before consuming it left its answer"
    );

    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent,
        Some(seq),
    );
    let fork = fork.await.unwrap().id;
    deliver(fork.clone()).await;
    assert!(
        answering(&fork).await.is_empty(),
        "its parent's turn is not its own"
    );

    let summary = ChatMessage::assistant("summary");
    db::replace_history_with_summary(&pool, &parent, &summary)
        .await
        .unwrap();
    assert!(answering(&parent).await.is_empty());
    let notice = Row::continue_notice(vec![first.clone()]);
    executor.store_row(&parent, notice).await.unwrap();
    assert_eq!(answering(&parent).await, [first.as_str()]);
    db::mark_message_processed(&pool, &first).await.unwrap();
    assert!(answering(&parent).await.is_empty(), "the turn is over");
    assert_eq!(
        db::get_agent_inbox(&pool, &parent, false).await.unwrap()[0].id,
        queued
    );
}

#[test]
fn cap_tool_response_envelopes_only_oversize_content() {
    let small = json!({"results": ["a", "b", "c"]}).to_string();
    assert_eq!(cap_tool_response(small.clone(), "web_search"), small);

    let big = "x".repeat(MAX_TOOL_RESPONSE_CHARS + 10_000);
    let out = cap_tool_response(big.clone(), "web_search");
    let parsed: serde_json::Value =
        serde_json::from_str(&out).expect("envelope must be valid JSON");
    assert_eq!(parsed["truncated"], json!(true));
    assert_eq!(parsed["original_len"].as_u64().unwrap() as usize, big.len());
    assert_eq!(parsed["tool_name"], json!("web_search"));
    assert_eq!(
        parsed["head"].as_str().unwrap().len(),
        MAX_TOOL_RESPONSE_CHARS
    );
    assert!(parsed["note"].as_str().unwrap().contains("truncated"));

    // The envelope overhead stays small, never close to 2x the cap.
    let out = cap_tool_response(
        "y".repeat(MAX_TOOL_RESPONSE_CHARS * 2),
        "mcp_telegram_send_message",
    );
    assert!(out.len() < MAX_TOOL_RESPONSE_CHARS + 1_000);
}

#[test]
fn send_message_dup_cap_is_per_target_and_send_message_only() {
    let send = |to: &str| json!({ "to_agent": to, "payload": "hi" });
    let (alice, bob) = (send("alice"), send("bob"));
    let mut c = HashMap::new();
    for _ in 0..3 {
        assert!(check_send_message_dup_cap(&mut c, "send_message", &alice, 3).is_none());
    }
    assert_eq!(c.get("send_message:alice").copied(), Some(3));
    let err = check_send_message_dup_cap(&mut c, "send_message", &alice, 3)
        .expect("fourth call must be blocked");
    assert!(err.contains("alice"), "error must name the target: {err}");
    assert!(err.contains("cap: 3"), "error must name the cap: {err}");
    assert!(
        err.contains("End your turn"),
        "error must give corrective action: {err}"
    );
    assert_eq!(
        c.get("send_message:alice").copied(),
        Some(3),
        "no count past the cap"
    );
    assert!(
        check_send_message_dup_cap(&mut c, "send_message", &bob, 3).is_none(),
        "bob has its own counter"
    );

    let mut c = HashMap::new();
    for _ in 0..50 {
        for tool in ["ask_agent", "spawn_agent"] {
            assert!(check_send_message_dup_cap(&mut c, tool, &alice, 3).is_none());
        }
    }
    // A callback reply derives its recipient from the DB, not `to_agent`.
    let reply = json!({ "callback_id": "cb-1", "payload": "ok" });
    for _ in 0..10 {
        assert!(check_send_message_dup_cap(&mut c, "send_message", &reply, 3).is_none());
    }
    assert!(c.is_empty(), "only capped sends are counted");
}

#[test]
fn failed_call_cap_trips_after_consecutive_identical_errors() {
    let mut c = HashMap::new();
    let args = json!({"questions": "[broken]"});
    let fp = args_fingerprint("ask_user", &args);
    for _ in 0..3 {
        assert!(check_failed_call_cap(&c, fp, 3).is_none());
        record_tool_outcome(&mut c, fp, true);
    }
    let err = check_failed_call_cap(&c, fp, 3).expect("breaker trips");
    assert!(err.contains("failed 3 times"), "{err}");
    assert!(err.contains("Do NOT retry"), "{err}");
}

#[test]
fn failed_call_cap_resets_on_success_and_ignores_different_args() {
    let mut c = HashMap::new();
    let args = json!({"path": "/a"});
    let fp = args_fingerprint("read_file", &args);
    record_tool_outcome(&mut c, fp, true);
    record_tool_outcome(&mut c, fp, true);
    record_tool_outcome(&mut c, fp, false);
    record_tool_outcome(&mut c, fp, true);
    assert!(check_failed_call_cap(&c, fp, 3).is_none());

    let other = args_fingerprint("read_file", &json!({"path": "/b"}));
    assert_ne!(fp, other);
    assert!(check_failed_call_cap(&c, other, 3).is_none());
    assert_ne!(fp, args_fingerprint("write_file", &args));
}

#[test]
fn count_tools_def_tokens_scales_with_number_of_tools() {
    let tool = |i: usize| {
        genai::chat::Tool::new(format!("t{i}"))
            .with_description("does the thing")
            .with_schema(json!({"type": "object"}))
    };
    let one_tokens = context::count_tools_def_tokens(&[tool(1)]);
    let many_tokens = context::count_tools_def_tokens(&(0..10).map(tool).collect::<Vec<_>>());
    assert!(one_tokens > 0);
    assert!(
        many_tokens > one_tokens * 5,
        "many_tokens={many_tokens} should be substantially larger than one_tokens={one_tokens}"
    );
}

#[test]
fn interrupted_tool_result_payload_carries_cause_and_state() {
    use crate::interrupt::InterruptCause;
    use crate::tools::DispatchState;
    let payload = |tool, cause, state: &DispatchState| {
        interrupted_tool_result_payload(tool, cause, state)
            .map(|s| serde_json::from_str::<serde_json::Value>(&s).unwrap())
    };
    let v = payload(
        "bash",
        InterruptCause::OperatorStop,
        &DispatchState::NotStarted,
    )
    .expect("OperatorStop must yield a synthetic payload");
    assert_eq!(v["state"], "not_started");
    assert_eq!(v["interrupted"], true);
    assert_eq!(v["cause"], "operator_stop");
    let error = v["error"].as_str().unwrap();
    assert!(
        error.contains("bash") && error.contains("operator_stop"),
        "{error}"
    );

    let v = payload(
        "http_get",
        InterruptCause::PriorityMessage,
        &DispatchState::Unknown,
    )
    .expect("PriorityMessage must yield a synthetic payload");
    assert_eq!(v["state"], "unknown");
    assert_eq!(v["cause"], "priority_message");

    // No next prompt after a termination needs the balance.
    let terminated = payload(
        "send_message",
        InterruptCause::Terminated,
        &DispatchState::NotStarted,
    );
    assert!(terminated.is_none());
}

#[test]
fn redact_tool_args_hides_sensitive_keys_and_truncates_long_values() {
    let sensitive = [
        "token",
        "password",
        "passwd",
        "secret",
        "bearer",
        "api_key",
        "apikey",
        "authorization",
        "credential",
        "apiKey",
        "BearerToken",
        "OAuthSecret",
        "clientCredential",
        "pAsSwOrD",
        "MY_API_KEY",
        "authToken",
    ];
    for key in sensitive {
        let out = redact_tool_args(&json!({ key: "sk-actually-a-real-looking-token" }));
        assert!(
            out.contains("[REDACTED]"),
            "{key} should redact; got: {out}"
        );
        assert!(
            !out.contains("sk-actually"),
            "{key} must not leak; got: {out}"
        );
    }

    let long = redact_tool_args(&json!({ "payload": "x".repeat(200) }));
    assert!(long.contains("payload:"));
    assert!(
        long.contains("(200 chars)") && long.contains("..."),
        "{long}"
    );
    assert!(long.len() < 200, "{long}");

    let short = redact_tool_args(&json!({ "to_agent": "alice", "msg_type": "standard" }));
    assert!(
        short.contains("alice") && short.contains("standard"),
        "{short}"
    );
    assert!(!short.contains("[REDACTED]"));

    assert!(redact_tool_args(&json!(["a", "b", "c"])).contains('a'));
    assert_eq!(redact_tool_args(&json!(42)), "42");

    let mixed = redact_tool_args(&json!({
        "url": "https://api.example.com/v1",
        "bearer": "sk-abc-123",
        "api_key": "key-xyz-456",
        "method": "POST",
    }));
    assert!(mixed.contains("bearer: [REDACTED]"), "{mixed}");
    assert!(mixed.contains("api_key: [REDACTED]"), "{mixed}");
    assert!(mixed.contains("https://api.example.com/v1") && mixed.contains("POST"));
    assert!(!mixed.contains("sk-abc-123") && !mixed.contains("key-xyz-456"));
}

#[test]
fn integration_mutating_tool_set_is_pinned() {
    let mut mutating: Vec<&str> = crate::tools::builtin_tool_names()
        .iter()
        .copied()
        .filter(|name| crate::tools::spec(name).is_some_and(|s| s.mutates_integrations))
        .collect();
    mutating.sort_unstable();
    assert_eq!(
        mutating,
        [
            "attach_integration",
            "create_http_integration",
            "create_inbound_webhook",
            "create_mcp_integration",
            "create_remote_mcp_integration",
            "create_schedule",
            "delete_http_integration",
            "delete_schedule",
            "install_common_integration",
            "uninstall_common_integration",
            "update_http_integration",
            "update_schedule",
        ]
    );
}

#[tokio::test]
async fn recursive_remove_is_offered_only_with_both_private_dirs() {
    let pool = crate::test_support::pool().await;
    let agent = crate::test_support::agent(&pool, "catalog").await;
    let dir = Some(std::path::PathBuf::from("/nonexistent/private"));
    for (workspace_dir, shared_dir) in [
        (None, None),
        (dir.clone(), None),
        (None, dir.clone()),
        (dir.clone(), dir.clone()),
    ] {
        let both = workspace_dir.is_some() && shared_dir.is_some();
        let mut ctx = ExecutorContext::for_tests(pool.clone(), crate::Config::default());
        ctx.workspace_dir = workspace_dir;
        ctx.shared_dir = shared_dir;
        let tools = ctx.render_tools(&agent).await.unwrap();
        let offered = tools
            .definitions()
            .iter()
            .any(|tool| tool.name.to_string() == "recursive_remove");
        assert_eq!(
            offered,
            both && crate::tools::recursive_remove_available(),
            "both private dirs set: {both}"
        );
    }
}

/// The executor's uploads and archive are in `dir`; a part may take 25,000 bytes.
fn settling(pool: &sqlx::SqlitePool, dir: &tempfile::TempDir) -> ExecutorContext {
    let mut config = crate::Config::default();
    config.uploads.dir = dir.path().to_str().unwrap().into();
    config.context.max_tokens = 100_000;
    let mut executor = ExecutorContext::for_tests(pool.clone(), config);
    executor.model = std::sync::Arc::new("claude-opus-4-8".into());
    executor
}

async fn load(executor: &ExecutorContext, id: &str) -> Vec<ChatMessage> {
    let (_tx, mut rx) = tokio::sync::watch::channel(None);
    let retry = &mut Default::default();
    let loaded = executor.load_provider_history(id, false, retry, &mut rx);
    loaded.await.unwrap().0
}

async fn append(pool: &sqlx::SqlitePool, id: &str, row: &ChatMessage, label: &str) {
    db::append_history_message(pool, id, row, None, Some(label))
        .await
        .unwrap();
}

/// Gives `id` a stored prompt, as its first turn does.
async fn adopt(pool: &sqlx::SqlitePool, id: &str) {
    let new = db::NewPrefix {
        instructions: &Default::default(),
        system: "system",
        tools: "tools",
        baked: &Default::default(),
        idle: false,
    };
    let stored = db::commit_prefix(pool, id, None, new).await;
    assert_eq!(stored.unwrap(), db::Committed::Stored);
}

fn write_file(id: &str, words: usize) -> ChatMessage {
    ChatMessage::from(vec![ToolCall {
        call_id: id.into(),
        fn_name: "write_file".into(),
        fn_arguments: json!({"content": "word ".repeat(words)}),
        thought_signatures: None,
    }])
}

#[tokio::test]
async fn an_oversized_part_is_cut_as_it_is_stored_and_never_after() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let mut executor = settling(&pool, &dir);
    executor.token_ratio = crate::context::calibration::TokenRatio::new(3.0);
    let id = test_support::agent(&pool, "writer").await.id;
    let result = |id: &str| ChatMessage::from(ToolResponse::new(id, "done"));
    let long = "word ".repeat(6_000);
    let found = ToolResponse::new("short", long.as_str());
    let thought = vec![
        ContentPart::ReasoningContent(long.clone()),
        ContentPart::Text("answer".into()),
    ];
    let thought = ChatMessage::assistant(MessageContent::from_parts(thought));
    // Stored for a larger window.
    append(&pool, &id, &write_file("sent", 6_000), "self").await;
    append(&pool, &id, &result("sent"), "self").await;
    let tap = test_support::tap(&executor.events, &id).await;
    let rows = [
        (ChatMessage::assistant(long.as_str()), "self", true),
        (write_file("short", 4_000), "self", false),
        (ChatMessage::from(found), "self", true),
        (write_file("new", 6_000), "self", true),
        (result("new"), "self", false),
        (thought, "self", true),
        // A tool's file, which is stored as a user row.
        (ChatMessage::user(long.as_str()), "self", true),
        (ChatMessage::system(long.as_str()), "system", false),
    ];
    let mut transcript = Vec::new();
    for (row, label, _) in &rows {
        let mut row = super::Row::new(row.clone(), label);
        row.meta.task_labels = [("new".to_string(), "Writes a file".to_string())].into();
        let commit = executor.commit_row(&id, &mut transcript, row);
        commit.await.unwrap();
    }
    let stored = db::get_history_messages(&pool, &id).await.unwrap();
    assert_eq!(json!(stored[0]), json!(write_file("sent", 6_000)));
    assert_eq!(json!(stored[2..]), json!(transcript));
    let live = test_support::queued(&tap);
    for (((row, _, cut), stored), live) in rows.iter().zip(&stored[2..]).zip(&live) {
        let text = json!(stored).to_string();
        assert_eq!(json!(stored) != json!(row), *cut, "{text:.200}");
        assert_eq!(text.contains("[Bounded context excerpt"), *cut);
        assert!(!*cut || text.len() < 26_000);
        let shown = &live["entry"]["content"];
        match row.content.parts().first().unwrap() {
            // Its label for the user is beside the call.
            ContentPart::ToolCall(call) => {
                assert_eq!(shown[0]["ToolCall"]["fn_arguments"], call.fn_arguments);
            }
            _ => assert_eq!(*shown, json!(row)["content"]),
        }
    }
    let entries = db::get_history_entries(&pool, &id, 10, 0, db::HistoryOrder::Asc);
    let entries = entries.await.unwrap();
    let kept = &entries[5]["content"][0]["ToolCall"];
    assert_eq!(kept["task_description"], "Writes a file");
    assert_eq!(kept["call_id"], "new");
    let lives = live.iter().map(|live| &live["entry"]);
    assert!(
        entries[2..].iter().eq(lives),
        "GET shows what the event did"
    );

    // Neither a new ratio nor a lost archive changes what was sent.
    let first = load(&executor, &id).await;
    executor.token_ratio = crate::context::calibration::TokenRatio::new(1.0);
    for file in std::fs::read_dir(dir.path()).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    assert_eq!(json!(load(&executor, &id).await), json!(first));
    assert_eq!(json!(first), json!(stored));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// The asker reads the text of a fork's reply from its rows.
#[tokio::test]
async fn a_fork_keeps_the_text_of_its_reply_whole_but_not_its_calls() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let executor = settling(&pool, &dir);
    let parent = test_support::agent(&pool, "parent").await.id;
    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent,
        Some(0),
    );
    let fork = fork.await.unwrap().id;
    for id in [&parent, &fork] {
        let mut reply = write_file("call", 6_000);
        let text = "word ".repeat(6_000);
        reply.content.insert(0, ContentPart::Text(text.clone()));
        let row = super::Row::new(reply, "self");
        let row = executor.store_row(id, row).await.unwrap();
        assert_eq!(row.content.first_text() == Some(&text), id == &fork);
        let args = json!(row.content.tool_calls()[0].fn_arguments);
        assert!(args["bounded_arguments"].is_string(), "{args:.200}");

        // An old version stored any whole for either.
        let text = text.repeat(3);
        append(&pool, id, &ChatMessage::assistant(text.as_str()), "self").await;
        let history = load(&executor, id).await;
        let last = history.last().unwrap().content.first_text();
        assert_eq!(last == Some(&text), id == &fork);
    }
}

/// The text of either history is far under the threshold.
#[tokio::test]
async fn answered_media_makes_a_history_due_for_a_compaction() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let mut executor = settling(&pool, &dir);
    executor.token_ratio = crate::context::calibration::TokenRatio::new(1.0);
    executor.context_config.compact_threshold = 1_500;
    let id = test_support::agent(&pool, "listener").await.id;
    let (_tx, mut rx) = tokio::sync::watch::channel(None);
    // Weighs 2,000 tokens.
    let sound = base64::Engine::encode(&base64::prelude::BASE64_STANDARD, vec![7; 1_000_000]);
    let sound = ContentPart::from_binary_base64("audio/wav", sound, Some("a.wav".into()));
    for (row, due) in [
        (ChatMessage::user(sound), false),
        (ChatMessage::assistant("heard"), true),
    ] {
        let row = super::Row::new(row, "self");
        executor.store_row(&id, row).await.unwrap();
        let history = db::get_history_messages(&pool, &id).await.unwrap();
        let retry = &mut Default::default();
        let (_, tokens) = executor
            .due_for_compaction(&id, history, retry, &mut rx)
            .await
            .unwrap();
        assert_eq!(tokens.is_some_and(|it| it >= 2_000), due, "{tokens:?}");
        assert_eq!(tokens.is_some(), due);
    }
}

/// A reply whose thinking Claude signed.
fn thinking(signature: &str) -> ChatMessage {
    let content = MessageContent::from_parts(vec![
        ContentPart::ReasoningContent("because ".repeat(10_000)),
        ContentPart::ThoughtSignature(signature.into()),
        ContentPart::Text("answer".into()),
    ]);
    let end = genai::chat::StreamEnd {
        captured_content: Some(content),
        ..Default::default()
    };
    crate::reasoning::captured_message(
        end,
        Some(ProviderName::Anthropic),
        genai::adapter::AdapterKind::Anthropic,
    )
}

/// Old versions sent an excerpt of each, but only the longest is cut now, and
/// only before the first prompt is stored.
#[tokio::test]
async fn long_rows_of_old_versions_are_cut_once_and_end_the_thinking_after_them() {
    for (words, adopted, cut) in [
        (2_200, false, false),
        (6_000, false, false),
        (14_000, false, true),
        (14_000, true, false),
    ] {
        let pool = test_support::pool().await;
        let dir = tempfile::tempdir().unwrap();
        let mut executor = settling(&pool, &dir);
        let id = test_support::agent(&pool, "veteran").await.id;
        if adopted {
            adopt(&pool, &id).await;
        }
        let long = ChatMessage::user("word ".repeat(words));
        let policy = ChatMessage::system("rule ".repeat(14_000));
        for (row, label) in [
            (ChatMessage::user("one"), "user:u:Tester"),
            (thinking("before"), "self"),
            (long.clone(), "user:u:Tester"),
            (thinking("after"), "self"),
            (ChatMessage::user("two"), "user:u:Tester"),
            (policy.clone(), "system"),
        ] {
            append(&pool, &id, &row, label).await;
        }
        let history = load(&executor, &id).await;
        let text = json!(history).to_string();
        assert!(text.contains("before"), "{text:.300}");
        assert_eq!(text.contains("after"), !cut, "{text:.300}");
        assert!(json!(history[1]).to_string().len() > 70_000, "signed");
        assert_eq!(json!(history[2]) != json!(long), cut);
        assert_eq!(json!(history[2]).to_string().len() < 65_536, !adopted);
        assert_eq!(json!(history[5]), json!(policy));
        let excluded = db::thinking_exclusions(&pool, &id).await.unwrap();
        assert_eq!(excluded.len(), usize::from(cut));
        // Whatever limits a request now, the same rows are sent.
        for (window, threshold, output, ratio) in [
            (50_000, 40_000, None, 3.0),
            (200_000, 136_000, None, 1.0),
            (200_000, 136_000, Some(8_000), 1.0),
            (1_000_000, 900_000, Some(8_000), 0.5),
        ] {
            executor.context_config.max_tokens = window;
            executor.context_config.compact_threshold = threshold;
            executor.max_output_override = output;
            executor.token_ratio = crate::context::calibration::TokenRatio::new(ratio);
            let again = load(&executor, &id).await;
            assert_eq!(json!(again), json!(history), "{words} {window} {output:?}");
        }
    }
}

#[tokio::test]
async fn a_fork_converts_only_the_parent_rows_that_it_sees() {
    let image = ContentPart::from_binary_base64("image/png", "b2xk", Some("old.png".into()));
    let image = ChatMessage::user(MessageContent::from_parts(vec![image]));
    for seen in [true, false] {
        let pool = test_support::pool().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.png"), "old").unwrap();
        let executor = settling(&pool, &dir);
        let parent = test_support::agent(&pool, "parent").await.id;
        append(&pool, &parent, &thinking("first"), "self").await;
        if seen {
            append(&pool, &parent, &image, "self").await;
        }
        append(&pool, &parent, &thinking("second"), "self").await;
        let last = db::get_latest_history_rowid(&pool, &parent).await.unwrap();
        let fork = db::create_ephemeral_agent(
            &pool, "fork", None, None, None, None, None, None, &parent, last,
        );
        let fork = fork.await.unwrap().id;
        if !seen {
            append(&pool, &parent, &image, "self").await;
        }
        append(&pool, &parent, &thinking("third"), "self").await;
        sqlx::query("UPDATE agent_history SET message_json = 'broken' WHERE seq = 1")
            .execute(&pool)
            .await
            .unwrap();
        append(&pool, &fork, &ChatMessage::user("ask"), "system").await;
        append(&pool, &fork, &thinking("own"), "self").await;

        load(&executor, &fork).await;
        let parents = db::get_history_messages(&pool, &parent).await.unwrap();
        let embedded = json!(parents).to_string().contains("Base64");
        assert_eq!(embedded, !seen);
        for (id, bound) in [(&parent, 2), (&fork, 2)] {
            let excluded = db::thinking_exclusions(&pool, id).await.unwrap();
            assert_eq!(excluded.len(), if seen { bound } else { 0 });
        }
    }
}

#[tokio::test]
async fn a_fork_cuts_the_old_rows_of_an_idle_parent_but_only_copies_of_a_busy_ones() {
    let text = "日本 log line\n".repeat(10_000);
    // Quotes double as the arguments are measured: the row is smaller.
    let mut call = write_file("one", 0);
    let args = json!({"content": "\"".repeat(20_000)});
    call.content = MessageContent::from_tool_calls(vec![ToolCall {
        fn_arguments: args.clone(),
        ..call.content.tool_calls()[0].clone()
    }]);
    for (whole, original) in [
        (ChatMessage::user(text.as_str()), text),
        (call, args.to_string()),
    ] {
        let pool = test_support::pool().await;
        let dir = tempfile::tempdir().unwrap();
        let mut executor = settling(&pool, &dir);
        executor.workspace_config.enabled = true;
        executor.workspace_config.root = dir.path().display().to_string();
        let parent = test_support::agent(&pool, "parent").await.id;
        let private = |id: &str| dir.path().join("agents").join(id);
        std::fs::create_dir_all(private(&parent)).unwrap();
        append(&pool, &parent, &whole, "self").await;
        let rows = async |id: &str| db::get_history_messages(&pool, id).await.unwrap();
        for status in ["executing", "idle"] {
            let last = db::get_latest_history_rowid(&pool, &parent).await.unwrap();
            let fork = db::create_ephemeral_agent(
                &pool, "fork", None, None, None, None, None, None, &parent, last,
            );
            let fork = fork.await.unwrap().id;
            sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
                .bind(status)
                .bind(&parent)
                .execute(&pool)
                .await
                .unwrap();
            std::fs::create_dir_all(private(&fork)).unwrap();
            executor.workspace_dir = Some(private(&fork));
            let loaded = load(&executor, &fork).await;
            let sent = rows(&fork).await;
            let old = json!(sent[0]).to_string();
            assert!(old.contains("[Bounded context excerpt") && old.len() < 64 * 1024);

            let idle = status == "idle";
            let of_parent = rows(&parent).await;
            assert_eq!(json!(of_parent[0]) != json!(whole), idle);
            assert_eq!(json!(of_parent) == json!(sent), idle);
            let saver = private(if idle { &parent } else { &fork });
            let files = std::fs::read_dir(saver).unwrap();
            let files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
            assert!(files.len() == 1 && old.contains(files[0].to_str().unwrap()));
            assert!(std::fs::read_to_string(&files[0]).unwrap() == original);
            assert!(json!(load(&executor, &fork).await) == json!(loaded));
        }
    }
}

#[tokio::test]
async fn a_row_is_not_replaced_for_a_fork_once_a_turn_of_its_agent_has_begun() {
    let pool = test_support::pool().await;
    let id = test_support::agent(&pool, "parent").await.id;
    append(&pool, &id, &ChatMessage::user("whole"), "self").await;
    let rows = StoredRow::all(&pool, &id).await.unwrap();
    for (status, stored) in [
        ("executing", "whole"),
        ("reconnecting", "whole"),
        ("idle", "cut"),
    ] {
        sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let cut = json!(ChatMessage::user("cut")).to_string();
        let replaced = rows[0].0.replace(&pool, &cut, Some("self"), &[], true);
        let replaced = replaced.await.unwrap();
        assert_eq!(replaced, stored == "cut", "{status}");
        let history = db::get_history_messages(&pool, &id).await.unwrap();
        assert_eq!(history[0].content.first_text(), Some(stored));
    }
}

#[tokio::test]
async fn files_that_old_versions_embedded_are_taken_out_once_with_their_own_provenance() {
    use base64::prelude::{Engine, BASE64_STANDARD};
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let executor = settling(&pool, &dir);
    let id = test_support::agent(&pool, "veteran").await.id;
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind(executor.model.as_str())
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let deliver = async |row: &ChatMessage, attachments: Option<&[String]>| {
        let message = db::NewMessage {
            attachments,
            ..db::NewMessage::new(&db::MessageSender::System, &id, "attached")
        };
        let message = db::create_message(&pool, message).await.unwrap().id;
        let row = db::append_history_message(&pool, &id, row, Some(&message), Some("system"));
        row.await.unwrap();
    };
    let png = include_bytes!("../../../tests/fixtures/media/static.png");
    let image = |bytes: &[u8], name: &str| {
        let encoded = BASE64_STANDARD.encode(bytes);
        ContentPart::from_binary_base64("image/png", encoded, Some(name.into()))
    };
    std::fs::write(dir.path().join("kept.png"), "broken").unwrap();
    std::fs::write(dir.path().join("native.png"), png).unwrap();
    let inline = ContentPart::Text("\n--- File: a.py ---\nprint()\n--- End file ---".into());
    let attached = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .map(|name| format!("/uploads/{name}"))
            .collect()
    };
    for (part, attachments) in [
        (inline.clone(), Some(attached(&["a.py"]))),
        // The same text, but written by the user.
        (inline.clone(), None),
        (
            image(b"<html></html>", "a.html"),
            Some(attached(&["a.html"])),
        ),
        (image(png, "native.png"), None),
        (image(b"broken", "kept.png"), None),
        (image(b"broken", "gone.png"), None),
    ] {
        let row = ChatMessage::user(MessageContent::from_parts(vec![part]));
        deliver(&row, attachments.as_deref()).await;
    }

    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &id,
        db::get_latest_history_rowid(&pool, &id).await.unwrap(),
    );
    let fork = fork.await.unwrap().id;
    append(&pool, &id, &ChatMessage::assistant("seen"), "self").await;
    // It takes no images, but its parent does.
    let mut forked = settling(&pool, &dir);
    forked.model = std::sync::Arc::new("deepseek::deepseek-v4-pro".into());
    // Only the fork has a place to save an original.
    let workspace = tempfile::tempdir().unwrap();
    forked.workspace_dir = Some(workspace.path().into());
    forked.workspace_config.enabled = true;
    forked.workspace_config.root = workspace.path().join("none").display().to_string();
    db::append_history_message(
        &pool,
        &fork,
        &ChatMessage::user("ask"),
        None,
        Some("system"),
    )
    .await
    .unwrap();
    let before = db::get_history_messages(&pool, &id).await.unwrap();
    load(&forked, &fork).await;
    let stored = db::get_history_messages(&pool, &id).await.unwrap();
    assert_eq!(json!(stored), json!(before));
    let stored = db::get_history_messages(&pool, &fork).await.unwrap();
    let sent = json!(stored).to_string();
    assert!(!sent.contains("Base64") && sent.contains(workspace.path().to_str().unwrap()));

    // What the agent stores is what every later request says.
    let first = load(&executor, &id).await;
    let stored = db::get_history_messages(&pool, &id).await.unwrap();
    let text = |at: usize| stored[at].content.first_text().unwrap_or_default();
    assert!(text(0).starts_with("[Historical text attachment: a.py; 7 bytes"));
    assert_eq!(json!(stored[1].content.parts()[0]), json!(inline));
    assert!(text(2).starts_with("[Historical text attachment: a.html; 13 bytes"));
    let native = stored[3].content.binaries()[0];
    assert!(json!(native).to_string().contains(SCHEME));
    let note = MediaNote::of(native).unwrap();
    assert_eq!(note.sent_to.as_deref(), Some("claude-opus-4-8"));
    assert!(text(4).starts_with("[File: kept.png (image/png) at "));
    let saved = text(5).strip_prefix("[File: gone.png (image/png) at ");
    let (saved, _) = saved.unwrap().split_once(" — ").unwrap();
    assert!(saved.ends_with(".png"), "{saved}");
    assert_eq!(std::fs::read(saved).unwrap(), b"broken");
    std::fs::remove_file(dir.path().join("kept.png")).unwrap();
    assert_eq!(json!(load(&executor, &id).await), json!(first));
    assert_eq!(
        json!(db::get_history_messages(&pool, &id).await.unwrap()),
        json!(stored)
    );
}

#[tokio::test]
async fn text_over_the_byte_bound_asks_for_a_compaction() {
    let pool = test_support::pool().await;
    let dir = tempfile::tempdir().unwrap();
    let executor = settling(&pool, &dir);
    let id = test_support::agent(&pool, "packed").await.id;
    adopt(&pool, &id).await;
    let (_tx, mut rx) = tokio::sync::watch::channel(None);
    let row = ChatMessage::user("a".repeat(600_000));
    for (rows, over) in [(1, false), (2, true)] {
        append(&pool, &id, &row, "user:u:Tester").await;
        for snapshot in [false, true] {
            let retry = &mut Default::default();
            let (history, must_compact) = executor
                .load_provider_history(&id, snapshot, retry, &mut rx)
                .await
                .unwrap();
            assert_eq!(must_compact, over);
            assert_eq!(history.len(), rows);
        }
    }
}

#[tokio::test]
async fn priority_during_a_history_load_never_requires_truncation() {
    let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
    let executor = ExecutorContext::for_tests(pool, Default::default());
    let cause = InterruptCause::PriorityMessage;
    let (_tx, mut rx) = tokio::sync::watch::channel(Some(cause));
    let error = executor
        .load_provider_history("agent", false, &mut Default::default(), &mut rx)
        .await
        .unwrap_err();
    assert_eq!(crate::dispatcher::halt_message_for_error(&error), None);
    assert!(matches!(
        error,
        crate::executor::ExecutorError::Interrupted {
            cause: InterruptCause::PriorityMessage
        }
    ));
}
