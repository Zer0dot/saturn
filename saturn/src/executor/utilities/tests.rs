use super::*;
use crate::context;
use crate::provider_keys::ProviderName;
use genai::chat::ReasoningEffort;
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
    use genai::chat::StopReason;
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
        let call = |id: &str, fn_arguments| ToolCall {
            call_id: id.into(),
            fn_name: "bash".into(),
            fn_arguments,
            thought_signatures: None,
        };
        let mut calls = vec![call("whole", ls.clone()), call("probed", args.clone())];
        let parts = calls.iter().cloned().map(ContentPart::ToolCall);
        let mut msg = ChatMessage::assistant(MessageContent::from_parts(parts.collect::<Vec<_>>()));
        let stubbed = stub_cut_off_tool_calls(&mut msg, &mut calls, finished);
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
        let (tools, ..) = ctx.build_tool_artifacts(&agent).await;
        let offered = tools
            .iter()
            .any(|tool| tool.name.to_string() == "recursive_remove");
        assert_eq!(
            offered,
            both && crate::tools::recursive_remove_available(),
            "both private dirs set: {both}"
        );
    }
}
