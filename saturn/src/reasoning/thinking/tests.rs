use super::*;
use crate::reasoning::{captured_message, prepare_replay};
use genai::chat::{StreamEnd, ToolCall};
use proptest::prelude::*;

const MODEL: &str = "claude-opus-5-6";

fn captured(parts: Vec<ContentPart>) -> ChatMessage {
    captured_message(
        StreamEnd {
            captured_content: Some(MessageContent::from_parts(parts)),
            ..Default::default()
        },
        Some(ProviderName::Anthropic),
        AdapterKind::Anthropic,
    )
}

fn replay(message: ChatMessage) -> ChatMessage {
    prepare_replay(message, Some(ProviderName::Anthropic), MODEL)
}

fn tool(signatures: Vec<String>) -> ContentPart {
    ContentPart::ToolCall(ToolCall {
        call_id: "lookup-id".into(),
        fn_name: "lookup".into(),
        fn_arguments: json!({"n":2}),
        thought_signatures: (!signatures.is_empty()).then_some(signatures),
    })
}

fn signed(indices: &[usize], mirrored_only: bool) -> ChatMessage {
    let mut parts = vec![ContentPart::Text("before".into())];
    let mut signatures = vec![];
    for i in indices {
        parts.push(ContentPart::ReasoningContent(format!("summary{i}")));
        signatures.push(format!("sig{i}"));
    }
    parts.push(tool(signatures.clone()));
    if !mirrored_only {
        parts.extend(signatures.into_iter().map(ContentPart::ThoughtSignature));
    }
    parts.push(ContentPart::Text("after".into()));
    captured(parts)
}

proptest! {
    #[test]
    fn dropped_pairs_leave_other_pairs_and_tools_intact(mask in prop::collection::vec(any::<bool>(), 1..16), mirrored in any::<bool>()) {
        let all: Vec<_> = (0..mask.len()).collect();
        let kept: Vec<_> = all.iter().copied().filter(|&i| !mask[i]).collect();
        let mut messages = [signed(&all, mirrored)];
        let chat = ChatRequest::new(vec![replay(messages[0].clone())]);
        let paths: Vec<_> = all.iter().filter(|&&i| mask[i]).map(|i| format!("messages.0.content.{}", i + if mirrored {0} else {2})).collect();
        let exclusions = confirmed_drops(&chat, &paths).unwrap();
        exclude_thinking(&mut messages, &exclusions);
        let expected = serde_json::to_value(signed(&kept, mirrored)).unwrap();
        prop_assert_eq!(serde_json::to_value(&messages[0]).unwrap(), expected.clone());
        exclude_thinking(&mut messages, &exclusions);
        prop_assert_eq!(serde_json::to_value(&messages[0]).unwrap(), expected);
    }
}

#[test]
fn unknown_or_ambiguous_drop_aborts_the_report() {
    let msg = replay(signed(&[0], false));
    let valid = "messages.0.content.2".to_owned();
    let chat = ChatRequest::new(vec![msg.clone()]);
    for bad in ["messages.0.content.1", "messages.0.content.99", "unknown"] {
        assert_eq!(confirmed_drops(&chat, &[valid.clone(), bad.into()]), None);
    }
    let duplicate = ChatRequest::new(vec![msg.clone(), msg]);
    for i in 0..2 {
        assert_eq!(
            confirmed_drops(&duplicate, &[format!("messages.{i}.content.2")]),
            None
        );
    }
}

#[test]
fn exclusions_require_anthropic_provenance_and_do_not_shift_rows() {
    let trusted = captured(vec![ContentPart::from_custom(
        json!({"type":"redacted_thinking","data":"secret"}),
        None,
    )]);
    let legacy = replay(trusted.clone());
    let mut messages = vec![trusted.clone(), legacy.clone()];
    for (provider, adapter) in [
        (ProviderName::OpenAI, AdapterKind::Anthropic),
        (ProviderName::Anthropic, AdapterKind::Gemini),
    ] {
        messages.push(captured_message(
            StreamEnd {
                captured_content: Some(legacy.content.clone()),
                ..Default::default()
            },
            Some(provider),
            adapter,
        ));
    }
    let untouched = serde_json::to_value(&messages[1..]).unwrap();
    assert!(messages[1..]
        .iter()
        .all(|m| native_thinking_digests(m).is_empty()));
    exclude_thinking(&mut messages, &native_thinking_digests(&trusted));
    assert!(messages[0].content.parts().is_empty());
    assert_eq!(serde_json::to_value(&messages[1..]).unwrap(), untouched);
}

/// The Messages request body genai builds for `chat`.
async fn wire(chat: &ChatRequest) -> serde_json::Value {
    use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
    let server = wiremock::MockServer::start().await;
    let endpoint = format!("{}/", server.uri());
    let resolver =
        ServiceTargetResolver::from_resolver_fn(move |mut target: genai::ServiceTarget| {
            target.endpoint = Endpoint::from_owned(endpoint.clone());
            target.auth = AuthData::from_single("test-key");
            Ok(target)
        });
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .unwrap();
    client
        .exec_chat(MODEL, chat.clone(), None)
        .await
        .unwrap_err();
    let requests = server.received_requests().await.unwrap();
    requests[0].body_json().unwrap()
}

#[tokio::test]
async fn drop_paths_follow_anthropic_wire_positions() {
    let redacted =
        ContentPart::from_custom(json!({"type":"redacted_thinking","data":"same"}), None);
    let visible = ContentPart::from_custom(
        json!({"type":"thinking","thinking":"summary","signature":"same"}),
        None,
    );
    let mut message = captured(vec![
        ContentPart::ThoughtSignature("unpaired".into()),
        redacted.clone(),
        visible.clone(),
    ]);
    let chat = ChatRequest::new(vec![
        ChatMessage::system("system"),
        ChatMessage::user("user"),
        ChatMessage::tool("text"),
        replay(signed(&[0], true)),
        replay(signed(&[1], false)),
        replay(message.clone()),
    ]);
    let body = wire(&chat).await;
    for (i, j, expected) in [
        (2, 0, signed(&[0], true)),
        (3, 2, signed(&[1], false)),
        (4, 0, captured(vec![redacted])),
        (4, 1, captured(vec![visible.clone()])),
    ] {
        let block = &body["messages"][i]["content"][j];
        assert_eq!(
            block["type"],
            if (i, j) == (4, 0) {
                "redacted_thinking"
            } else {
                "thinking"
            }
        );
        let drops = confirmed_drops(&chat, &[format!("messages.{i}.content.{j}")]).unwrap();
        assert_eq!(drops, native_thinking_digests(&expected));
        if (i, j) == (4, 0) {
            exclude_thinking(std::slice::from_mut(&mut message), &drops);
            assert_eq!(
                native_thinking_digests(&message),
                native_thinking_digests(&captured(vec![visible.clone()]))
            );
        }
    }
}

#[tokio::test]
async fn every_part_kind_in_every_role_shifts_paths_like_the_wire() {
    let kinds = [
        ContentPart::Text("text".into()),
        ContentPart::from_binary_base64("image/png", "AA==", None),
        tool(vec![]),
        ContentPart::ToolResponse(genai::chat::ToolResponse::new("lookup-id", "found")),
        ContentPart::ThoughtSignature("unpaired".into()),
        ContentPart::ReasoningContent("unpaired".into()),
        ContentPart::from_custom(json!({"type":"reasoning.text","text":"gateway"}), None),
        ContentPart::from_custom(json!({"type":"server_tool_use"}), None),
        ContentPart::from_custom(
            json!({"type":"anthropic_text_block", "block":{"type":"text", "citations":[{}]}}),
            None,
        ),
        ContentPart::from_custom(
            json!({"type":"openai_resp_item", "item":{"type":"message"}}),
            None,
        ),
    ];
    let mut messages = vec![];
    for kind in kinds {
        for role in [
            ChatRole::System,
            ChatRole::User,
            ChatRole::Assistant,
            ChatRole::Tool,
        ] {
            messages.push(ChatMessage::new(role, vec![kind.clone()]));
            let id = messages.len();
            messages.push(replay(signed(&[id], false)));
        }
        for mirrored in [true, false] {
            let id = messages.len();
            let mut parts = vec![kind.clone()];
            parts.extend(replay(signed(&[id], mirrored)).content.into_parts());
            messages.push(ChatMessage::assistant(parts));
        }
    }
    let chat = ChatRequest::new(messages);
    let body = wire(&chat).await;
    let sent = body["messages"].as_array().unwrap();
    let mut signed_blocks = 0;
    for i in 0..=sent.len() {
        for j in 0..8 {
            let block = &body["messages"][i]["content"][j];
            let expected = block["signature"].as_str().and_then(signature);
            signed_blocks += usize::from(expected.is_some());
            assert_eq!(
                confirmed_drops(&chat, &[format!("messages.{i}.content.{j}")]),
                expected.map(|digest| BTreeSet::from([digest])),
                "messages.{i}.content.{j}: {block}"
            );
        }
    }
    // An extra signature unpairs one row, an extra summary unpairs both.
    assert_eq!(signed_blocks, 10 * 6 - 3);
}

#[test]
fn encrypted_reasoning_is_left_out_with_its_copies_and_nothing_else() {
    let responses = |parts: Vec<ContentPart>| {
        let end = StreamEnd {
            captured_content: Some(MessageContent::from_parts(parts)),
            ..Default::default()
        };
        captured_message(end, Some(ProviderName::OpenAI), AdapterKind::OpenAIResp)
    };
    let item = |id: &str, encrypted: &str| {
        let item = json!({"type":"reasoning", "id":id, "encrypted_content":encrypted});
        ContentPart::from_custom(item, None)
    };
    let said = json!({"type":"openai_resp_item", "item":{"type":"message", "id":"msg_1"}});
    let said = [
        ContentPart::from_custom(said, None),
        ContentPart::Text("said".into()),
    ];
    let row = |thought: &[ContentPart]| responses([thought, &said].concat());
    let old = |values: &[&str]| {
        let values: Vec<String> = values.iter().map(|value| value.to_string()).collect();
        let thoughts = values.iter().cloned().map(ContentPart::ThoughtSignature);
        responses(thoughts.chain([tool(values.clone())]).collect())
    };
    let other = captured(vec![ContentPart::ThoughtSignature("a".into())]);

    let refused = [row(&[item("rs_1", "a")]), old(&["b", "c"])];
    let digests = encrypted_digests(&ChatRequest::new(refused.to_vec()));
    assert_eq!(digests.len(), 3);
    let mut rows = refused.to_vec();
    rows.extend([row(&[item("rs_2", "d")]), old(&["b", "d"]), other.clone()]);
    exclude_thinking(&mut rows, &digests);
    let kept = [
        row(&[]),
        old(&[]),
        row(&[item("rs_2", "d")]),
        old(&["d"]),
        other,
    ];
    assert_eq!(
        serde_json::to_value(&rows).unwrap(),
        serde_json::to_value(kept).unwrap()
    );
}
