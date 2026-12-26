mod thinking;
pub(crate) use thinking::{
    confirmed_drops, encrypted_digests, exclude_thinking, free_id, free_id_digests,
    native_thinking_digests,
};

use crate::config::Destination;
use crate::provider_keys::ProviderName;
use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ContentPart, CustomPart, MessageContent, StreamEnd};
use serde_json::{json, Value};
use std::borrow::Cow;

pub(crate) const PROVENANCE: &str = "saturn_reasoning_provenance";

/// The wire that `model` speaks at `provider`.
pub(crate) fn protocol(provider: Option<ProviderName>, model: &str) -> Value {
    json!({"provider": provider, "adapter": AdapterKind::from_model(model).ok()})
}

fn marker(part: &ContentPart) -> Option<&Value> {
    let custom = part.as_custom()?;
    (custom.typ() == Some(PROVENANCE)).then_some(&custom.data)
}

pub(crate) fn is_provenance(part: &ContentPart) -> bool {
    marker(part).is_some()
}

/// OpenRouter's `reasoning_details` block; strict OpenAI-wire endpoints reject
/// the field.
fn is_gateway_reasoning(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Custom(custom)
        if custom.typ().is_some_and(|typ| typ.starts_with("reasoning.")))
}

fn has_protocol(message: &ChatMessage, expected: Value) -> bool {
    let mut markers = message.content.parts().iter().filter_map(marker);
    markers.any(|marker| marker["protocol"] == expected)
}

/// The item id, phase, status or citations of the text or call after it. Any
/// destination may get it: genai sends it only over the wire it came by.
pub(crate) fn is_header(part: &ContentPart) -> bool {
    let ContentPart::Custom(custom) = part else {
        return false;
    };
    let item = custom.openai_resp_item().map(|item| &item["type"]);
    custom.typ() == Some(CustomPart::ANTHROPIC_TEXT_BLOCK)
        || item.is_some_and(|typ| {
            typ == "message" || typ == "function_call" || typ == "custom_tool_call"
        })
}

pub(crate) fn is_private_part(part: &ContentPart) -> bool {
    match part {
        ContentPart::ThoughtSignature(_) => true,
        ContentPart::Custom(_) => !is_header(part),
        _ => false,
    }
}

/// Whether a provider signed a part of `message`.
pub(crate) fn is_signed(message: &ChatMessage) -> bool {
    message.content.parts().iter().any(|part| {
        is_private_part(part)
            || matches!(part, ContentPart::ToolCall(call) if call.thought_signatures.is_some())
    })
}

/// Whether `message` holds anything that a provider may refuse to take back.
pub(crate) fn has_private_state(message: &ChatMessage) -> bool {
    is_signed(message)
        || message
            .content
            .parts()
            .iter()
            .any(|part| free_id(part).is_some())
}

/// Whether `message` holds reasoning in any form.
pub(crate) fn is_reasoned(message: &ChatMessage) -> bool {
    is_signed(message)
        || (message.content.parts().iter())
            .any(|part| matches!(part, ContentPart::ReasoningContent(_)))
}

fn needs_provenance(part: &ContentPart) -> bool {
    (is_private_part(part) && !is_provenance(part))
        || matches!(part, ContentPart::ReasoningContent(_))
        || matches!(part, ContentPart::ToolCall(call) if call.thought_signatures.is_some())
}

/// The whole reply. No destination may read its reasoning before [`bind`].
pub(crate) fn captured_message(
    end: StreamEnd,
    provider: Option<ProviderName>,
    adapter: AdapterKind,
) -> ChatMessage {
    let mut parts = end.captured_content.unwrap_or_default().into_parts();
    parts.retain(|part| !is_provenance(part) && !is_gateway_reasoning(part));
    // The items of an answer that says nothing.
    if parts.iter().all(is_header) {
        parts.clear();
    }
    let mut content = MessageContent::from_parts(parts);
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
    let mut message = ChatMessage::assistant(content);
    mark(&mut message, provider, adapter);
    message
}

/// Names the wire that `message`'s reasoning came over, if it has any.
fn mark(message: &mut ChatMessage, provider: Option<ProviderName>, adapter: AdapterKind) {
    if message.content.parts().iter().any(needs_provenance) {
        let protocol = json!({"provider": provider, "adapter": adapter});
        let marker = json!({"type": PROVENANCE, "protocol": protocol, "binding": null});
        message.content.push(ContentPart::from_custom(marker, None));
    }
}

/// Marks what arrived of a reply before an interrupt. Its thinking is not
/// signed yet, so on Anthropic it names no provider and matches no request.
pub(crate) fn mark_partial(
    message: &mut ChatMessage,
    provider: Option<ProviderName>,
    adapter: AdapterKind,
    binding: Option<&str>,
) {
    let provider = provider.filter(|provider| *provider != ProviderName::Anthropic);
    mark(message, provider, adapter);
    bind(message, binding);
}

fn markers_mut(message: &mut ChatMessage) -> impl Iterator<Item = &mut Value> {
    let parts = message.content.iter_mut();
    parts.filter_map(|part| match part {
        ContentPart::Custom(custom) if custom.typ() == Some(PROVENANCE) => Some(&mut custom.data),
        _ => None,
    })
}

/// Records which destination can read the reply's private state.
pub(crate) fn bind(message: &mut ChatMessage, binding: Option<&str>) {
    markers_mut(message).for_each(|marker| marker["binding"] = json!(binding));
}

/// Bound elsewhere than `binding`, or to a destination nobody knows. A marker
/// from before bindings has none: any known destination counts as its own.
fn is_foreign(marker: &Value, binding: Option<&str>) -> bool {
    let issuer = marker.get("binding").map(Value::as_str);
    binding.is_none() || issuer.is_some_and(|issuer| issuer != binding)
}

/// From before replies named their destination, over the wire `protocol`.
fn is_unbound(marker: &Value, protocol: &Value) -> bool {
    marker.get("binding").is_none() && marker["protocol"] == *protocol
}

pub(crate) fn has_unbound(message: &ChatMessage, protocol: &Value) -> bool {
    let mut markers = message.content.parts().iter().filter_map(marker);
    markers.any(|marker| is_unbound(marker, protocol))
}

/// Binds what `message` holds from before bindings, if it came by `protocol`.
pub(crate) fn adopt(message: &mut ChatMessage, protocol: &Value, binding: &str) {
    markers_mut(message)
        .filter(|marker| is_unbound(marker, protocol))
        .for_each(|marker| marker["binding"] = json!(binding));
}

/// Makes replay drop the reasoning that another destination issued.
pub(crate) fn disown_foreign(message: &mut ChatMessage, binding: Option<&str>) {
    markers_mut(message)
        .filter(|marker| is_foreign(marker, binding))
        .for_each(|marker| marker["protocol"] = Value::Null);
}

/// `rows` after [`disown_foreign`], copied only when it changes one.
pub(crate) fn for_destination<'a>(
    rows: &'a [ChatMessage],
    binding: Option<&str>,
) -> Cow<'a, [ChatMessage]> {
    let mut rows = Cow::Borrowed(rows);
    let mut markers = rows
        .iter()
        .flat_map(|row| row.content.parts())
        .filter_map(marker);
    if markers.any(|marker| is_foreign(marker, binding)) {
        for row in rows.to_mut() {
            disown_foreign(row, binding);
        }
    }
    rows
}

/// Drops the readable reasoning of `rows` that another destination issued, for
/// a request that quotes them as text. An unbound marker tells only its wire.
pub(crate) fn omit_foreign(rows: &mut [ChatMessage], destination: &Destination, model: &str) {
    let own_wire = protocol(destination.provider, model);
    let foreign = |marker: &Value| {
        is_foreign(marker, destination.binding.as_deref())
            || marker.get("binding").is_none() && marker["protocol"] != own_wire
    };
    for row in rows {
        if row.content.parts().iter().filter_map(marker).any(foreign) {
            omit_reasoning(row);
        }
    }
}

pub(crate) fn omit_reasoning(message: &mut ChatMessage) {
    let parts = std::mem::take(&mut message.content).into_parts();
    let said = parts
        .into_iter()
        .filter(|part| !part.is_reasoning_content());
    message.content = MessageContent::from_parts(said.collect::<Vec<_>>());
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
            part if is_provenance(&part) || (!trusted && is_private_part(&part)) => None,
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

    /// An unbound marker is from before bindings, and still names its wire.
    #[test]
    fn a_quoting_request_omits_only_what_another_destination_issued() {
        let model = "deepseek::deepseek-v4-pro";
        let here = crate::config::resolve_destination(
            &Default::default(),
            &Default::default(),
            "install key",
            model,
        );
        let bound = here.binding.clone().unwrap();
        for (issuer, binding, kept) in [
            (ProviderName::DeepSeek, None, true),
            (ProviderName::Moonshot, None, false),
            (ProviderName::DeepSeek, Some(json!(bound)), true),
            (ProviderName::Moonshot, Some(json!(bound)), true),
            (ProviderName::DeepSeek, Some(json!("elsewhere")), false),
            (ProviderName::DeepSeek, Some(Value::Null), false),
        ] {
            let mut row = ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::ReasoningContent("readable".into()),
                ContentPart::Text("answer".into()),
            ]));
            mark(&mut row, Some(issuer), AdapterKind::DeepSeek);
            for marker in markers_mut(&mut row) {
                match &binding {
                    Some(binding) => marker["binding"] = binding.clone(),
                    None => drop(marker.as_object_mut().unwrap().remove("binding")),
                }
            }
            omit_foreign(std::slice::from_mut(&mut row), &here, model);
            assert_eq!(row.content.first_text(), Some("answer"));
            let left = row.content.contains_reasoning_content();
            assert_eq!(left, kept, "{issuer:?} {binding:?}");
        }
    }

    #[test]
    fn replay_keeps_reasoning_only_for_the_destination_that_issued_it() {
        let (provider, model) = (Some(ProviderName::Anthropic), "claude-opus-4-8");
        let captured = || {
            let parts = vec![
                ContentPart::ThoughtSignature("opaque".into()),
                ContentPart::ReasoningContent("readable".into()),
                ContentPart::from_custom(json!({"type":"redacted_thinking","data":"r"}), None),
                ContentPart::Text("answer".into()),
                ContentPart::ToolCall(ToolCall {
                    call_id: "call".into(),
                    fn_name: "lookup".into(),
                    fn_arguments: json!({}),
                    thought_signatures: Some(vec!["opaque".into()]),
                }),
            ];
            let captured_content = Some(MessageContent::from_parts(parts));
            let end = StreamEnd {
                captured_content,
                ..Default::default()
            };
            captured_message(end, provider, AdapterKind::Anthropic)
        };
        let bound = |binding| {
            let mut message = captured();
            bind(&mut message, binding);
            message
        };
        let sent = |message: &ChatMessage, binding| {
            let rows = for_destination(std::slice::from_ref(message), binding);
            let parts = prepare_replay(rows[0].clone(), provider, model).content;
            serde_json::to_value(parts).unwrap()
        };
        let mut legacy = captured();
        for marker in markers_mut(&mut legacy) {
            marker.as_object_mut().unwrap().remove("binding");
        }
        let whole = sent(&bound(Some("a")), Some("a"));
        assert_eq!(whole.as_array().unwrap().len(), 5);
        let bare = json!([{"Text":"answer"},
            {"ToolCall":{"call_id":"call","fn_name":"lookup","fn_arguments":{}}}]);
        for (issuer, binding, kept) in [
            (Some("a"), Some("a"), true),
            (Some("a"), Some("b"), false),
            (Some("a"), None, false),
            (None, Some("a"), false),
            (None, None, false),
        ] {
            let expected = if kept { &whole } else { &bare };
            assert_eq!(
                &sent(&bound(issuer), binding),
                expected,
                "{issuer:?} {binding:?}"
            );
        }
        assert_eq!(sent(&captured(), Some("a")), bare, "never bound");

        let (own, other) = (protocol(provider, model), protocol(None, model));
        adopt(&mut legacy, &other, "a");
        assert!(has_unbound(&legacy, &own) && !has_unbound(&legacy, &other));
        assert_eq!(sent(&legacy, Some("a")), whole, "from before bindings");
        assert_eq!(sent(&legacy, Some("b")), whole, "nobody took it yet");
        assert_eq!(sent(&legacy, None), bare, "nobody knows the taker");
        adopt(&mut legacy, &own, "a");
        assert!(!has_unbound(&legacy, &own));
        assert_eq!(sent(&legacy, Some("a")), whole, "adopted");
        assert_eq!(sent(&legacy, Some("b")), bare, "adopted elsewhere");

        let rows = [legacy, bound(Some("a"))];
        assert!(matches!(
            for_destination(&rows, Some("a")),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn a_partial_reply_keeps_its_reasoning_only_where_unsigned_thinking_may_return() {
        use ProviderName::{Anthropic, DeepSeek};
        for (provider, adapter, model, kept) in [
            (
                DeepSeek,
                AdapterKind::DeepSeek,
                "deepseek::deepseek-v4-pro",
                true,
            ),
            (Anthropic, AdapterKind::Anthropic, "claude-opus-4-8", false),
        ] {
            let thought = ContentPart::ReasoningContent("cut".into());
            let mut partial = ChatMessage::assistant(thought);
            mark_partial(&mut partial, Some(provider), adapter, Some("a"));
            for (binding, kept) in [("a", kept), ("b", false)] {
                let rows = for_destination(std::slice::from_ref(&partial), Some(binding));
                let sent = prepare_replay(rows[0].clone(), Some(provider), model);
                assert_eq!(sent.content.parts().len(), kept as usize, "{model}");
            }
        }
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
