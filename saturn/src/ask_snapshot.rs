//! Read-only Ask views of a running turn. Provider-private replay state is
//! never part of a side exchange; unfinished tool calls get explicit pending
//! results, not invented successful effects or replayed tool invocations.

use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};

#[derive(Default)]
pub(crate) struct ActiveAskContext {
    history: Vec<ChatMessage>,
    partial_text: String,
}

pub(crate) fn public_history(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    project(messages.iter().cloned())
}

fn project(messages: impl Iterator<Item = ChatMessage>) -> Vec<ChatMessage> {
    public_history_with_metadata(messages.map(|message| (message, ())))
        .into_iter()
        .map(|(message, ())| message)
        .collect()
}

/// Keep provenance paired with its message even when private-only rows vanish.
pub(crate) fn public_history_with_metadata<T>(
    messages: impl IntoIterator<Item = (ChatMessage, T)>,
) -> Vec<(ChatMessage, T)> {
    let mut history: Vec<_> = messages
        .into_iter()
        .filter_map(|(message, metadata)| {
            let parts: Vec<_> = message
                .content
                .into_parts()
                .into_iter()
                .filter_map(|part| match part {
                    ContentPart::ReasoningContent(_)
                    | ContentPart::ThoughtSignature(_)
                    | ContentPart::Custom(_) => None,
                    ContentPart::ToolCall(mut call) => {
                        call.thought_signatures = None;
                        Some(ContentPart::ToolCall(call))
                    }
                    other => Some(other),
                })
                .collect();
            if parts.is_empty() {
                return None;
            }
            Some((
                ChatMessage {
                    role: message.role,
                    content: MessageContent::from_parts(parts),
                    options: None,
                },
                metadata,
            ))
        })
        .collect();
    // An unfinished thinking/tool turn cannot be resumed without private blocks.
    if let Some(last) = history
        .iter()
        .rposition(|(m, _)| m.role == ChatRole::Assistant)
    {
        if !history[last].0.content.tool_calls().is_empty() {
            for (message, _) in &mut history[last..] {
                let parts: Vec<_> = message.content.parts().iter().map(|part| match part {
                    ContentPart::ToolCall(call) => ContentPart::Text(format!(
                        "[Snapshot tool call {}: {}({}). A call alone does not establish its outcome.]",
                        call.call_id, call.fn_name, call.fn_arguments)),
                    ContentPart::ToolResponse(response) => ContentPart::Text(format!(
                        "[Snapshot tool response {}: {}]", response.call_id, response.content)),
                    part => part.clone(),
                }).collect();
                message.content = MessageContent::from_parts(parts);
                if message.role == ChatRole::Tool {
                    message.role = ChatRole::User;
                }
            }
        }
    }
    history
}

type SharedContext = std::sync::Arc<std::sync::Mutex<Option<ActiveAskContext>>>;

fn context(map: &crate::InterruptMap, agent_id: &str) -> Option<SharedContext> {
    map.lock()
        .unwrap()
        .get(agent_id)
        .map(|entry| entry.ask_context.clone())
}

/// Capture without signaling the receiver or acquiring its finalization lock.
pub(crate) fn capture(map: &crate::InterruptMap, agent_id: &str) -> Option<Vec<ChatMessage>> {
    let context = context(map, agent_id)?;
    let guard = context.lock().unwrap();
    let context = guard.as_ref()?;
    let mut messages = context.history.clone();
    if !context.partial_text.is_empty() {
        messages.push(ChatMessage::assistant(context.partial_text.clone()));
    }
    Some(messages)
}

/// Bound to one turn: a late writer must not publish into its successor.
pub(crate) struct Publisher(SharedContext);

impl Publisher {
    pub(crate) fn for_turn(
        map: &crate::InterruptMap,
        agent_id: &str,
        ephemeral_parent_id: Option<&str>,
    ) -> Option<Self> {
        if ephemeral_parent_id.is_some() {
            return None;
        }
        context(map, agent_id).map(Self)
    }

    /// The fork builds its own standing prompt; retain other system history rows.
    pub(crate) fn publish(&self, messages: &[ChatMessage]) {
        self.replace(messages.iter().skip(1).cloned());
    }

    fn replace(&self, messages: impl Iterator<Item = ChatMessage>) {
        let history = project(messages);
        *self.0.lock().unwrap() = Some(ActiveAskContext {
            history,
            partial_text: String::new(),
        });
    }

    pub(crate) fn text(&self, delta: &str) {
        if let Some(context) = self.0.lock().unwrap().as_mut() {
            context.partial_text.push_str(delta);
        }
    }

    /// Unknown tool effects remain explicit, balanced history, not executable work.
    pub(crate) fn tools(
        &self,
        messages: &[ChatMessage],
        assistant: &ChatMessage,
        calls: &[ToolCall],
        responses: &[ToolResponse],
        binary: Option<ChatMessage>,
    ) {
        let results = calls.iter().map(|call| {
            let response = responses
                .iter()
                .find(|response| response.call_id == call.call_id)
                .cloned()
                .unwrap_or_else(|| {
                    ToolResponse::new(
                        call.call_id.clone(),
                        "[Ask snapshot: this tool call has no observed result yet. Its effects are unknown; do not replay it.]",
                    )
                });
            ChatMessage::from(response)
        });
        self.replace(
            messages
                .iter()
                .chain([assistant])
                .skip(1)
                .cloned()
                .chain(results)
                .chain(binary),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn() -> (
        crate::InterruptMap,
        tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    ) {
        let map: crate::InterruptMap = Default::default();
        let (sender, receiver) = tokio::sync::watch::channel(None);
        map.lock().unwrap().insert("receiver".into(), sender.into());
        (map, receiver)
    }

    #[test]
    fn only_the_registered_persistent_turn_can_publish() {
        let (map, _) = turn();
        assert!(Publisher::for_turn(&map, "receiver", Some("parent")).is_none());
        assert!(Publisher::for_turn(&map, "absent", None).is_none());
        let previous = Publisher::for_turn(&map, "receiver", None).unwrap();
        let (sender, _receiver) = tokio::sync::watch::channel(None);
        map.lock().unwrap().insert("receiver".into(), sender.into());
        previous.publish(&[ChatMessage::system("first"), ChatMessage::user("old")]);
        assert!(capture(&map, "receiver").is_none());
    }

    #[test]
    fn active_public_snapshot_is_frozen_and_does_not_signal_or_leak_private_state() {
        let (map, receiver) = turn();
        let messages = vec![
            ChatMessage::system("runtime identity"),
            ChatMessage::user("active input"),
            ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::Text("public previous answer".into()),
                ContentPart::ReasoningContent("private thought".into()),
                ContentPart::ThoughtSignature("private signature".into()),
                ContentPart::from_custom(
                    serde_json::json!({"type":"redacted_thinking","data":"private opaque"}),
                    None,
                ),
            ])),
        ];
        let publisher = Publisher::for_turn(&map, "receiver", None).unwrap();
        publisher.publish(&messages);
        publisher.text("partial public text");
        let frozen = capture(&map, "receiver").unwrap();
        publisher.text(" later output");
        let json = serde_json::to_string(&frozen).unwrap();
        assert!(json.contains("active input") && json.contains("partial public text"));
        for private in [
            "runtime identity",
            "private thought",
            "private signature",
            "private opaque",
            "later output",
        ] {
            assert!(!json.contains(private));
        }
        assert_eq!(*receiver.borrow(), None);
        map.lock().unwrap().remove("receiver");
        assert!(
            capture(&map, "receiver").is_none(),
            "turn removal revokes the active view"
        );
        assert!(serde_json::to_string(&frozen)
            .unwrap()
            .contains("partial public text"));
    }

    #[test]
    fn tool_snapshot_preserves_known_result_and_marks_unobserved_effects() {
        let (map, _) = turn();
        let calls: Vec<ToolCall> = serde_json::from_value(serde_json::json!([
            {"call_id":"known","fn_name":"read_file","fn_arguments":{},"thought_signatures":["private"]},
            {"call_id":"pending","fn_name":"bash","fn_arguments":{"command":"do not replay"}}
        ])).unwrap();
        let assistant = ChatMessage::assistant(MessageContent::from_parts(
            calls
                .iter()
                .cloned()
                .map(ContentPart::ToolCall)
                .collect::<Vec<_>>(),
        ));
        Publisher::for_turn(&map, "receiver", None).unwrap().tools(
            &[ChatMessage::system("identity"), ChatMessage::user("input")],
            &assistant,
            &calls,
            &[ToolResponse::new("known", "actual result")],
            None,
        );
        let view = capture(&map, "receiver").unwrap();
        let json = serde_json::to_string(&view).unwrap();
        assert!(json.contains("actual result") && json.contains("effects are unknown"));
        assert!(!json.contains("private"));
        assert_eq!(view.len(), 4);
        assert!(view.iter().all(|m| m.content.tool_calls().is_empty()));
        assert!(view.iter().all(|m| m
            .content
            .parts()
            .iter()
            .all(|p| !matches!(p, ContentPart::ToolResponse(_)))));
        assert_eq!(view[2].role, ChatRole::User);
        assert_eq!(view[3].role, ChatRole::User);
    }

    #[test]
    fn public_projection_keeps_metadata_with_its_own_row_when_private_rows_disappear() {
        let view = public_history_with_metadata([
            (
                ChatMessage::assistant(ContentPart::ReasoningContent("private-only".into())),
                "private metadata",
            ),
            (ChatMessage::user("real question"), "question sender"),
            (
                ChatMessage::assistant(MessageContent::from_parts(vec![
                    ContentPart::Text("real answer".into()),
                    ContentPart::ReasoningContent("private reasoning".into()),
                    ContentPart::ThoughtSignature("private signature".into()),
                ])),
                "answer sender",
            ),
        ]);
        assert_eq!(view.len(), 2);
        assert_eq!(view[0].1, "question sender");
        assert_eq!(view[1].1, "answer sender");
        let json = serde_json::to_string(&view).unwrap();
        assert!(json.contains("real question") && json.contains("real answer"));
        assert!(!json.contains("private"));
    }

    #[test]
    fn completed_historical_tool_rounds_remain_native() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "call_id":"complete", "fn_name":"read_file", "fn_arguments":{}
        }))
        .unwrap();
        let complete = [
            ChatMessage::from(vec![call]),
            ChatMessage::from(ToolResponse::new("complete", "observed result")),
            ChatMessage::assistant("genuine public completion"),
            ChatMessage::user("new turn"),
        ];
        let view = public_history(&complete);
        assert_eq!(view[0].content.tool_calls().len(), 1);
        assert_eq!(view[1].role, ChatRole::Tool);
        assert!(matches!(
            &view[1].content.parts()[0],
            ContentPart::ToolResponse(_)
        ));
    }
}
