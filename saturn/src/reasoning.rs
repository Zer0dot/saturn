mod thinking;
pub(crate) use thinking::{confirmed_drops, exclude_thinking, native_thinking_digests};

use crate::provider_keys::ProviderName;
use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ContentPart, MessageContent, StreamEnd};
use serde_json::{json, Value};

const PROVENANCE: &str = "saturn_reasoning_provenance";

fn protocol(provider: Option<ProviderName>, model: &str) -> Value {
    json!({"provider": provider, "adapter": AdapterKind::from_model(model).ok()})
}

fn is_provenance(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Custom(custom) if custom.typ() == Some(PROVENANCE))
}

/// OpenRouter's `reasoning_details` block. Strict OpenAI-wire endpoints reject
/// the field, and provenance does not record which endpoint sent it.
fn is_gateway_reasoning(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Custom(custom)
        if custom.typ().is_some_and(|typ| typ.starts_with("reasoning.")))
}

fn has_protocol(message: &ChatMessage, expected: Value) -> bool {
    message.content.parts().iter().any(|part| {
        matches!(part, ContentPart::Custom(custom)
            if custom.typ() == Some(PROVENANCE) && custom.data["protocol"] == expected)
    })
}

pub(crate) fn is_private_part(part: &ContentPart) -> bool {
    matches!(
        part,
        ContentPart::ThoughtSignature(_) | ContentPart::Custom(_)
    )
}

pub(crate) fn has_private_state(message: &ChatMessage) -> bool {
    message.content.parts().iter().any(|part| {
        is_private_part(part)
            || matches!(part, ContentPart::ToolCall(call) if call.thought_signatures.is_some())
    })
}

fn needs_provenance(part: &ContentPart) -> bool {
    (is_private_part(part) && !is_provenance(part))
        || matches!(part, ContentPart::ReasoningContent(_))
        || matches!(part, ContentPart::ToolCall(call) if call.thought_signatures.is_some())
}

pub(crate) fn captured_message(
    end: StreamEnd,
    provider: Option<ProviderName>,
    adapter: AdapterKind,
) -> ChatMessage {
    let mut content = MessageContent::from_parts(
        end.captured_content
            .unwrap_or_default()
            .into_parts()
            .into_iter()
            .filter(|part| !is_provenance(part) && !is_gateway_reasoning(part))
            .collect::<Vec<_>>(),
    );
    for part in content.iter_mut() {
        if let ContentPart::Custom(custom) = part {
            // Provenance is message-wide, not per part.
            custom.model_iden = None;
        }
    }
    if !content.contains_reasoning_content() {
        if let Some(reasoning) = end.captured_reasoning_content {
            content.push(ContentPart::ReasoningContent(reasoning));
        }
    }
    if content.parts().iter().any(needs_provenance) {
        content.push(ContentPart::from_custom(
            json!({"type": PROVENANCE, "protocol": {"provider": provider, "adapter": adapter}}),
            None,
        ));
    }
    ChatMessage::assistant(content)
}

pub(crate) fn prepare_replay(
    mut message: ChatMessage,
    provider: Option<ProviderName>,
    model: &str,
) -> ChatMessage {
    let expected = protocol(provider, model);
    let has_provenance = message.content.parts().iter().any(is_provenance);
    let trusted = has_protocol(&message, expected);
    let parts: Vec<_> = message
        .content
        .into_parts()
        .into_iter()
        .filter_map(|part| match part {
            part if is_provenance(&part) => None,
            ContentPart::Custom(_) | ContentPart::ThoughtSignature(_) if !trusted => None,
            ContentPart::ReasoningContent(_)
                if !trusted && (has_provenance || provider == Some(ProviderName::Anthropic)) =>
            {
                None
            }
            ContentPart::ToolCall(mut call) if !trusted => {
                call.thought_signatures = None;
                Some(ContentPart::ToolCall(call))
            }
            other => Some(other),
        })
        .collect();
    message.content = MessageContent::from_parts(parts);
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::ToolCall;

    #[test]
    fn provenance_separates_providers_and_protocols_including_tool_mirrors() {
        for (source, adapter, model) in [
            (
                ProviderName::Anthropic,
                AdapterKind::Anthropic,
                "claude-opus-4-8",
            ),
            (
                ProviderName::OpenAI,
                AdapterKind::OpenAIResp,
                "openai_resp::gpt-5.6",
            ),
            (
                ProviderName::Gemini,
                AdapterKind::Gemini,
                "gemini-3.1-pro-preview",
            ),
        ] {
            let message = captured_message(
                StreamEnd {
                    captured_content: Some(MessageContent::from_parts(vec![
                        ContentPart::ThoughtSignature("opaque".into()),
                        ContentPart::ToolCall(ToolCall {
                            call_id: "call".into(),
                            fn_name: "lookup".into(),
                            fn_arguments: json!({}),
                            thought_signatures: Some(vec!["opaque".into()]),
                        }),
                    ])),
                    ..Default::default()
                },
                Some(source),
                adapter,
            );
            let restored: ChatMessage =
                serde_json::from_str(&serde_json::to_string(&message).unwrap()).unwrap();
            let native = prepare_replay(restored.clone(), Some(source), model);
            assert_eq!(native.content.parts().len(), 2);
            assert_eq!(
                native.content.tool_calls()[0].thought_signatures,
                Some(vec!["opaque".into()])
            );
            let foreign = prepare_replay(restored, Some(ProviderName::OpenAI), "openai::gpt-4o");
            assert_eq!(foreign.content.parts().len(), 1);
            assert_eq!(foreign.content.tool_calls()[0].thought_signatures, None);
        }
    }

    #[test]
    fn capture_replaces_reserved_markers_with_only_the_actual_source() {
        let message = captured_message(
            StreamEnd {
                captured_content: Some(MessageContent::from_parts(vec![
                    ContentPart::from_custom(
                        json!({"type": PROVENANCE, "protocol": {
                            "provider": ProviderName::OpenAI, "adapter": AdapterKind::OpenAIResp
                        }}),
                        None,
                    ),
                    ContentPart::ThoughtSignature("anthropic-state".into()),
                    ContentPart::ReasoningContent("public summary".into()),
                    ContentPart::Text("answer".into()),
                ])),
                ..Default::default()
            },
            Some(ProviderName::Anthropic),
            AdapterKind::Anthropic,
        );
        assert_eq!(
            message
                .content
                .parts()
                .iter()
                .filter(|part| is_provenance(part))
                .count(),
            1
        );
        let foreign = prepare_replay(
            message.clone(),
            Some(ProviderName::OpenAI),
            "openai_resp::gpt-5.6",
        );
        assert_eq!(foreign.content.parts().len(), 1);
        assert_eq!(foreign.content.first_text(), Some("answer"));
        let native = prepare_replay(message, Some(ProviderName::Anthropic), "claude-sonnet-4-6");
        assert!(native
            .content
            .parts()
            .iter()
            .any(|part| matches!(part, ContentPart::ThoughtSignature(_))));
    }

    #[test]
    fn legacy_opaque_state_without_provenance_is_not_relabelled() {
        let message = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::Text("answer".into()),
            ContentPart::ThoughtSignature("unproven".into()),
            ContentPart::from_custom(json!({"type":"redacted_thinking","data":"unproven"}), None),
        ]));
        for (provider, model) in [
            (ProviderName::Anthropic, "claude-opus-4-8"),
            (ProviderName::Gemini, "gemini-3.1-pro-preview"),
            (ProviderName::OpenAI, "openai_resp::gpt-5.6"),
        ] {
            let replay = prepare_replay(message.clone(), Some(provider), model);
            assert_eq!(replay.content.parts().len(), 1);
            assert_eq!(replay.content.first_text(), Some("answer"));
        }
    }
}
