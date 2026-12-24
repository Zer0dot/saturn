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

#[tokio::test]
async fn drop_paths_follow_anthropic_wire_positions() {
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
        ChatMessage::tool("ignored"),
        replay(signed(&[0], true)),
        replay(signed(&[1], false)),
        replay(message.clone()),
    ]);
    client
        .exec_chat(MODEL, chat.clone(), None)
        .await
        .unwrap_err();
    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = requests[0].body_json().unwrap();
    for (i, j, expected) in [
        (1, 0, signed(&[0], true)),
        (2, 2, signed(&[1], false)),
        (3, 0, captured(vec![redacted])),
        (3, 1, captured(vec![visible.clone()])),
    ] {
        let block = &body["messages"][i]["content"][j];
        assert_eq!(
            block["type"],
            if (i, j) == (3, 0) {
                "redacted_thinking"
            } else {
                "thinking"
            }
        );
        let drops = confirmed_drops(&chat, &[format!("messages.{i}.content.{j}")]).unwrap();
        assert_eq!(drops, native_thinking_digests(&expected));
        if (i, j) == (3, 0) {
            exclude_thinking(std::slice::from_mut(&mut message), &drops);
            assert_eq!(
                native_thinking_digests(&message),
                native_thinking_digests(&captured(vec![visible.clone()]))
            );
        }
    }
}
