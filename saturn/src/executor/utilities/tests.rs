use super::*;
use crate::context;
use crate::provider_keys::ProviderName;

#[test]
fn off_plus_moonshot_sends_thinking_disabled_body() {
    let opts = provider_chat_options("off", Some(ProviderName::Moonshot), true, "kimi-k2.6");
    assert_eq!(
        opts.extra_body,
        Some(serde_json::json!({"thinking": {"type": "disabled"}})),
        "Moonshot models think by default; explicit off must send the disable dialect"
    );
    assert!(opts.reasoning_effort.is_none());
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
        Some(serde_json::json!({"reasoning": {"effort": "none"}}))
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
fn off_plus_moonshot_without_disable_support_sends_nothing() {
    // kimi-k2.7-code forces thinking on (400s on `disabled`). `off` must
    // become a best-effort no-op for it, not an error-triggering body.
    let opts = provider_chat_options("off", Some(ProviderName::Moonshot), false, "kimi-k2.7-code");
    assert!(opts.extra_body.is_none());
    assert!(opts.reasoning_effort.is_none());
}

#[test]
fn off_on_other_providers_leaves_options_unset() {
    // genai sends reasoning_effort for ANY model when set, and OpenAI
    // rejects it on non-reasoning models - so off stays "unset" outside
    // Moonshot rather than sending an explicit "none".
    for provider in [
        Some(ProviderName::OpenAI),
        Some(ProviderName::Anthropic),
        None,
    ] {
        let opts = provider_chat_options("off", provider, true, "claude-opus-4-8");
        assert!(opts.extra_body.is_none());
        assert!(opts.reasoning_effort.is_none());
    }
}

#[test]
fn effort_keyword_is_provider_agnostic() {
    let opts = provider_chat_options("high", Some(ProviderName::Moonshot), true, "kimi-k2.6");
    assert!(matches!(
        opts.reasoning_effort,
        Some(genai::chat::ReasoningEffort::High)
    ));
    assert!(opts.extra_body.is_none());
}

#[test]
fn xhigh_and_max_are_retained_only_for_extended_effort_adapters() {
    use genai::chat::ReasoningEffort;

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
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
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

    let endpoint = format!("{}/", server.uri());
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        },
    );
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds");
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
fn unset_effort_is_not_off() {
    // "" means never-configured, not "disable" - no dialect fires.
    let opts = provider_chat_options("", Some(ProviderName::Moonshot), true, "kimi-k2.6");
    assert!(opts.extra_body.is_none());
    assert!(opts.reasoning_effort.is_none());
}

fn fallback_beta_headers_json(opts: &ChatOptions) -> Option<serde_json::Value> {
    opts.extra_headers
        .as_ref()
        .map(|h| serde_json::to_value(h).unwrap())
}

#[test]
fn fable_sends_adaptive_body_not_enabled_budget() {
    // The shim must send adaptive + output_config.effort and never set
    // reasoning_effort (genai would derive a conflicting body). Classifier
    // models also opt into the server-side refusal fallback: body param +
    // the beta header on the same request (the param 400s headerless).
    let opts = provider_chat_options("high", None, false, "claude-fable-5");
    assert_eq!(
        opts.extra_body,
        Some(serde_json::json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "high"},
            "fallbacks": [{"model": "claude-opus-4-8"}],
        }))
    );
    assert_eq!(
        fallback_beta_headers_json(&opts),
        Some(serde_json::json!({"anthropic-beta": "server-side-fallback-2026-06-01"}))
    );
    assert!(opts.reasoning_effort.is_none());
}

#[test]
fn opus_5_shimmed_with_refusal_fallback() {
    // Opus 5 needs the shim (genai's opus regex misses the bare id) and
    // carries refusal classifiers, so it gets fallbacks + header too.
    let opts = provider_chat_options("high", None, false, "claude-opus-5");
    assert_eq!(
        opts.extra_body,
        Some(serde_json::json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "high"},
            "fallbacks": [{"model": "claude-opus-4-8"}],
        }))
    );
    assert_eq!(
        fallback_beta_headers_json(&opts),
        Some(serde_json::json!({"anthropic-beta": "server-side-fallback-2026-06-01"}))
    );
    assert!(opts.reasoning_effort.is_none());
}

#[tokio::test]
async fn anthropic_wire_request_carries_fallbacks_and_beta_header() {
    // Wire-level lock: ChatOptions assertions alone can't prove genai
    // actually forwards extra_body and extra_headers onto the request.
    // Point a real genai client at a mock server and assert on the wire.
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "model": "claude-fable-5",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1},
        })))
        .mount(&server)
        .await;

    let endpoint = format!("{}/", server.uri());
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        },
    );
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds");

    let opts = provider_chat_options("high", None, false, "claude-fable-5");
    let req = genai::chat::ChatRequest::new(vec![ChatMessage::user("hi")]);
    client
        .exec_chat("claude-fable-5", req, Some(&opts))
        .await
        .expect("mock chat should succeed");

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let r = &received[0];
    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        body["fallbacks"],
        serde_json::json!([{"model": "claude-opus-4-8"}]),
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
fn sonnet_5_shimmed_but_sonnet_4_6_and_opus_4_8_are_not() {
    // sonnet-5 shims (explicit display/effort); sonnet-4-6 and opus-4-8
    // stay on the normal reasoning_effort path, no extra_body. sonnet-5
    // has no refusal classifier → no fallbacks key, no beta header.
    let s5 = provider_chat_options("medium", None, false, "claude-sonnet-5");
    assert_eq!(
        s5.extra_body,
        Some(serde_json::json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "medium"},
        }))
    );
    assert!(
        s5.extra_headers.is_none(),
        "no beta header without the param"
    );
    for m in ["claude-sonnet-4-6", "claude-opus-4-8"] {
        let opts = provider_chat_options("high", None, false, m);
        assert!(opts.extra_body.is_none(), "{m} must not be shimmed");
        assert!(matches!(
            opts.reasoning_effort,
            Some(genai::chat::ReasoningEffort::High)
        ));
    }
}

#[test]
fn fable_off_keeps_adaptive_without_effort() {
    // Always-on models can't disable thinking; "off" just omits the effort
    // knob, leaving adaptive thinking with the model's own default.
    let opts = provider_chat_options("off", None, false, "claude-fable-5");
    assert_eq!(
        opts.extra_body,
        Some(serde_json::json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "fallbacks": [{"model": "claude-opus-4-8"}],
        }))
    );
    assert!(opts.extra_headers.is_some(), "beta header rides the param");
    assert!(opts.reasoning_effort.is_none());
}

#[test]
fn refusal_stop_detected_by_raw_string_only() {
    use genai::chat::StopReason;
    // StopReason's PartialEq compares discriminant only, so Other("refusal")
    // must be matched by raw string — any other Other(...) is not a refusal.
    assert!(is_refusal_stop(Some(&StopReason::Other("refusal".into()))));
    assert!(!is_refusal_stop(Some(&StopReason::Other("failed".into()))));
    assert!(!is_refusal_stop(Some(&StopReason::Completed(
        "end_turn".into()
    ))));
    assert!(!is_refusal_stop(Some(&StopReason::ContentFilter(
        "content_filter".into()
    ))));
    assert!(!is_refusal_stop(None));
}

#[test]
fn cut_off_tool_arguments_become_an_empty_object() {
    let whole = ToolCall {
        call_id: "whole".into(),
        fn_name: "bash".into(),
        fn_arguments: serde_json::json!({"command": "ls"}),
        thought_signatures: None,
    };
    let cut = ToolCall {
        call_id: "cut".into(),
        fn_name: "write_file".into(),
        fn_arguments: serde_json::json!("{\"path\":\"a\",\"content\":\"hal"),
        thought_signatures: None,
    };
    let mut calls = vec![whole.clone(), cut.clone()];
    let mut msg = ChatMessage::assistant(MessageContent::from_parts(vec![
        ContentPart::ToolCall(whole),
        ContentPart::ToolCall(cut),
    ]));
    let ids = stub_cut_off_tool_calls(&mut msg, &mut calls);
    assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec!["cut".to_string()]);
    assert_eq!(calls[1].fn_arguments, serde_json::json!({}));
    assert_eq!(calls[0].fn_arguments, serde_json::json!({"command": "ls"}));
    let stored: Vec<_> = msg.content.tool_calls().into_iter().cloned().collect();
    assert_eq!(stored[1].fn_arguments, serde_json::json!({}));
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
fn truncated_stop_matches_only_the_token_ceiling() {
    use genai::chat::StopReason;
    for raw in ["max_tokens", "MAX_TOKENS", "length"] {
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
fn cap_tool_response_passes_short_content_through_untouched() {
    let small = serde_json::json!({"results": ["a", "b", "c"]}).to_string();
    let out = cap_tool_response(small.clone(), "web_search");
    assert_eq!(out, small);
}

fn send_msg_args(to: &str) -> serde_json::Value {
    serde_json::json!({ "to_agent": to, "payload": "hi" })
}

#[test]
fn dup_cap_allows_calls_under_limit() {
    let mut c = HashMap::new();
    let args = send_msg_args("alice");
    for _ in 0..3 {
        assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
    }
    assert_eq!(c.get("send_message:alice").copied(), Some(3));
}

#[test]
fn dup_cap_blocks_fourth_call_to_same_target() {
    let mut c = HashMap::new();
    let args = send_msg_args("alice");
    for _ in 0..3 {
        check_send_message_dup_cap(&mut c, "send_message", &args, 3);
    }
    let err = check_send_message_dup_cap(&mut c, "send_message", &args, 3)
        .expect("fourth call must be blocked");
    assert!(err.contains("alice"), "error must name the target: {err}");
    assert!(err.contains("cap: 3"), "error must name the cap: {err}");
    assert!(
        err.contains("End your turn"),
        "error must give corrective action: {err}"
    );
    // Counter must NOT increment past the cap.
    assert_eq!(c.get("send_message:alice").copied(), Some(3));
}

#[test]
fn dup_cap_per_target() {
    let mut c = HashMap::new();
    let alice = send_msg_args("alice");
    let bob = send_msg_args("bob");
    for _ in 0..3 {
        check_send_message_dup_cap(&mut c, "send_message", &alice, 3);
    }
    assert!(
        check_send_message_dup_cap(&mut c, "send_message", &alice, 3).is_some(),
        "alice should be capped"
    );
    assert!(
        check_send_message_dup_cap(&mut c, "send_message", &bob, 3).is_none(),
        "bob has its own counter and should pass"
    );
}

#[test]
fn dup_cap_only_applies_to_send_message() {
    let mut c = HashMap::new();
    let args = send_msg_args("alice");
    for _ in 0..50 {
        assert!(
            check_send_message_dup_cap(&mut c, "ask_agent", &args, 3).is_none(),
            "ask_agent is not capped"
        );
        assert!(
            check_send_message_dup_cap(&mut c, "spawn_agent", &args, 3).is_none(),
            "spawn_agent is not capped"
        );
    }
}

#[test]
fn dup_cap_missing_to_agent_returns_none() {
    // send_message used to respond to a callback derives the recipient
    // via db lookup, not the `to_agent` arg — those calls must bypass.
    let mut c = HashMap::new();
    let args = serde_json::json!({ "callback_id": "cb-1", "payload": "ok" });
    for _ in 0..10 {
        assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
    }
    assert!(c.is_empty(), "no counter entry when to_agent is absent");
}

#[test]
fn failed_call_cap_trips_after_consecutive_identical_errors() {
    let mut c = HashMap::new();
    let args = serde_json::json!({"questions": "[broken]"});
    let fp = args_fingerprint("ask_user", &args);
    for _ in 0..3 {
        assert!(check_failed_call_cap(&c, fp, 3).is_none());
        record_tool_outcome(&mut c, fp, true);
    }
    // 4th identical call: short-circuited with the do-not-retry error.
    let err = check_failed_call_cap(&c, fp, 3).expect("breaker trips");
    assert!(err.contains("failed 3 times"), "{err}");
    assert!(err.contains("Do NOT retry"), "{err}");
}

#[test]
fn failed_call_cap_resets_on_success_and_ignores_different_args() {
    let mut c = HashMap::new();
    let args = serde_json::json!({"path": "/a"});
    let fp = args_fingerprint("read_file", &args);
    record_tool_outcome(&mut c, fp, true);
    record_tool_outcome(&mut c, fp, true);
    // A success clears the streak — only CONSECUTIVE failures count.
    record_tool_outcome(&mut c, fp, false);
    record_tool_outcome(&mut c, fp, true);
    assert!(check_failed_call_cap(&c, fp, 3).is_none());

    // Different args (or tool) hash to a different fingerprint.
    let other = args_fingerprint("read_file", &serde_json::json!({"path": "/b"}));
    assert_ne!(fp, other);
    assert!(check_failed_call_cap(&c, other, 3).is_none());
    assert_ne!(fp, args_fingerprint("write_file", &args));
}

#[test]
fn cap_tool_response_truncates_oversize_content_into_envelope() {
    let big = "x".repeat(MAX_TOOL_RESPONSE_CHARS + 10_000);
    let original_len = big.len();
    let out = cap_tool_response(big, "web_search");
    let parsed: serde_json::Value =
        serde_json::from_str(&out).expect("envelope must be valid JSON");
    assert_eq!(parsed["truncated"], serde_json::json!(true));
    assert_eq!(
        parsed["original_len"].as_u64().unwrap() as usize,
        original_len
    );
    assert_eq!(parsed["tool_name"], serde_json::json!("web_search"));
    let head = parsed["head"].as_str().unwrap();
    assert_eq!(head.len(), MAX_TOOL_RESPONSE_CHARS);
    assert!(parsed["note"].as_str().unwrap().contains("truncated"));
}

#[test]
fn cap_tool_response_keeps_envelope_size_dominated_by_head() {
    let big = "y".repeat(MAX_TOOL_RESPONSE_CHARS * 2);
    let out = cap_tool_response(big, "mcp_telegram_send_message");
    // Envelope (truncated/original_len/tool_name/note) is bounded; the
    // capped output should be MAX + a small overhead, never close to 2×.
    assert!(out.len() < MAX_TOOL_RESPONSE_CHARS + 1_000);
}

#[test]
fn count_tools_def_tokens_scales_with_number_of_tools() {
    let one = vec![genai::chat::Tool::new("t1")
        .with_description("does the thing")
        .with_schema(serde_json::json!({"type": "object"}))];
    let many: Vec<_> = (0..10)
        .map(|i| {
            genai::chat::Tool::new(format!("t{}", i))
                .with_description("does the thing")
                .with_schema(serde_json::json!({"type": "object"}))
        })
        .collect();
    let one_tokens = context::count_tools_def_tokens(&one);
    let many_tokens = context::count_tools_def_tokens(&many);
    assert!(
        one_tokens > 0,
        "single tool should contribute non-zero tokens"
    );
    // Not exactly 10× because of name digit length, but clearly larger.
    assert!(
        many_tokens > one_tokens * 5,
        "many_tokens={} should be substantially larger than one_tokens={}",
        many_tokens,
        one_tokens,
    );
}

#[test]
fn interrupted_tool_result_payload_carries_cause_and_interrupted_flag() {
    // Wire-shape regression: next-turn LLM sees these as structured tool
    // failures; visualizer surfaces them as "interrupted" rows.
    let s = interrupted_tool_result_payload(
        "bash",
        crate::interrupt::InterruptCause::OperatorStop,
        &crate::tools::DispatchState::NotStarted,
    )
    .expect("OperatorStop must yield a synthetic payload");
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert_eq!(v["state"], "not_started");
    assert_eq!(v["interrupted"], true);
    assert_eq!(v["cause"], "operator_stop");
    assert!(
        v["error"].as_str().unwrap().contains("bash"),
        "error string should name the tool, got: {}",
        v["error"]
    );
    assert!(
        v["error"].as_str().unwrap().contains("operator_stop"),
        "error string should name the cause"
    );

    let p = interrupted_tool_result_payload(
        "http_get",
        crate::interrupt::InterruptCause::PriorityMessage,
        &crate::tools::DispatchState::Unknown,
    )
    .expect("PriorityMessage must yield a synthetic payload");
    let v: serde_json::Value = serde_json::from_str(&p).unwrap();
    assert_eq!(v["state"], "unknown");
    assert_eq!(v["cause"], "priority_message");
}

#[test]
fn interrupted_tool_result_payload_is_none_for_terminated() {
    // No next prompt after a termination, so no synthetic tool_result.
    assert!(interrupted_tool_result_payload(
        "send_message",
        crate::interrupt::InterruptCause::Terminated,
        &crate::tools::DispatchState::NotStarted,
    )
    .is_none());
}

#[test]
fn redact_tool_args_replaces_sensitive_key_values_with_redacted_marker() {
    // Each canonical sensitive-key variant maps to [REDACTED] regardless
    // of value length. Locks the SENSITIVE_KEY_SUBSTRINGS list.
    for key in [
        "token",
        "password",
        "passwd",
        "secret",
        "bearer",
        "api_key",
        "apikey",
        "authorization",
        "credential",
    ] {
        let args = serde_json::json!({ key: "sk-actually-a-real-looking-token" });
        let out = redact_tool_args(&args);
        assert!(
            out.contains("[REDACTED]"),
            "{} should redact; got: {}",
            key,
            out
        );
        assert!(
            !out.contains("sk-actually-a-real-looking-token"),
            "{} must NOT leak value; got: {}",
            key,
            out
        );
    }
}

#[test]
fn redact_tool_args_case_insensitive_substring_match_on_key() {
    // Catches case variants and substring keys: `apiKey`, `BearerToken`,
    // `OAuthSecret`, `clientCredential`, `pAsSwOrD`.
    for key in [
        "apiKey",
        "BearerToken",
        "OAuthSecret",
        "clientCredential",
        "pAsSwOrD",
        "MY_API_KEY",
        "authToken",
    ] {
        let args = serde_json::json!({ key: "leaky-value-xyz" });
        let out = redact_tool_args(&args);
        assert!(
            out.contains("[REDACTED]"),
            "{} should redact; got: {}",
            key,
            out
        );
        assert!(
            !out.contains("leaky-value-xyz"),
            "{} must NOT leak value; got: {}",
            key,
            out
        );
    }
}

#[test]
fn redact_tool_args_truncates_non_sensitive_long_values_with_char_count() {
    // Long `payload` (non-sensitive key) gets truncated, not redacted.
    let long_val = "x".repeat(200);
    let args = serde_json::json!({ "payload": long_val.clone() });
    let out = redact_tool_args(&args);
    assert!(out.contains("payload:"));
    assert!(
        out.contains("(200 chars)"),
        "should include char count; got: {}",
        out
    );
    assert!(
        out.contains("..."),
        "should include truncation marker; got: {}",
        out
    );
    // Truncated head is 80 chars + overhead, not the full 200.
    assert!(
        out.len() < long_val.len(),
        "output should be shorter than input"
    );
}

#[test]
fn redact_tool_args_passes_short_non_sensitive_values_through() {
    let args = serde_json::json!({ "to_agent": "alice", "msg_type": "standard" });
    let out = redact_tool_args(&args);
    // Both values present, not redacted, not truncated.
    assert!(out.contains("alice"), "got: {}", out);
    assert!(out.contains("standard"), "got: {}", out);
    assert!(!out.contains("[REDACTED]"));
}

#[test]
fn redact_tool_args_handles_non_object_args() {
    // Array / scalar — fall back to length-only truncation.
    let arr = serde_json::json!(["a", "b", "c"]);
    let out = redact_tool_args(&arr);
    assert!(out.contains("a"));

    let scalar = serde_json::json!(42);
    assert_eq!(redact_tool_args(&scalar), "42");
}

#[test]
fn redact_tool_args_multiple_sensitive_keys_all_redacted_independently() {
    let args = serde_json::json!({
        "url": "https://api.example.com/v1",
        "bearer": "sk-abc-123",
        "api_key": "key-xyz-456",
        "method": "POST",
    });
    let out = redact_tool_args(&args);
    // Sensitive keys both redacted.
    assert!(out.contains("bearer: [REDACTED]"), "got: {}", out);
    assert!(out.contains("api_key: [REDACTED]"), "got: {}", out);
    // Non-sensitive keys pass through with values.
    assert!(out.contains("https://api.example.com/v1"));
    assert!(out.contains("POST"));
    // No plaintext credentials leak.
    assert!(!out.contains("sk-abc-123"));
    assert!(!out.contains("key-xyz-456"));
}
