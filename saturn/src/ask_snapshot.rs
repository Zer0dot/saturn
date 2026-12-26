//! Read-only Ask views of a running turn. Provider-private replay state is
//! never part of a side exchange; unfinished tool calls get explicit pending
//! results, not invented successful effects or replayed tool invocations.

use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};
use serde_json::{json, Value};
use std::sync::Arc;

/// The running turn's transcript, shared with the executor and projected only
/// on capture, then the tool round in flight.
#[derive(Default)]
pub(crate) struct ActiveAskContext {
    history: Arc<Vec<ChatMessage>>,
    round: Vec<ChatMessage>,
    partial_text: String,
}

/// `message` without its reasoning, `None` if it holds nothing else.
pub(crate) fn public_message(message: ChatMessage) -> Option<ChatMessage> {
    let public = |part| match part {
        ContentPart::ReasoningContent(_) => None,
        part if crate::reasoning::is_private_part(&part) => None,
        ContentPart::ToolCall(mut call) => {
            call.thought_signatures = None;
            Some(ContentPart::ToolCall(call))
        }
        other => Some(other),
    };
    let parts = message.content.into_parts().into_iter();
    let parts: Vec<_> = parts.filter_map(public).collect();
    (!parts.is_empty()).then(|| ChatMessage {
        role: message.role,
        content: MessageContent::from_parts(parts),
        options: None,
    })
}

/// Keep provenance paired with its message even when private-only rows vanish.
pub(crate) fn public_history_with_metadata<T>(
    messages: impl IntoIterator<Item = (ChatMessage, T)>,
) -> Vec<(ChatMessage, T)> {
    public_rows(messages, |_| false)
}

/// The tool round that ends `messages` becomes text if a provider might refuse
/// it as it is or if `in_flight` holds for its calls.
fn public_rows<T>(
    messages: impl IntoIterator<Item = (ChatMessage, T)>,
    in_flight: impl Fn(&T) -> bool,
) -> Vec<(ChatMessage, T)> {
    let mut reasoned = false;
    let public = |(message, metadata)| {
        reasoned |= crate::reasoning::is_reasoned(&message);
        Some((public_message(message)?, metadata))
    };
    let mut history: Vec<_> = messages.into_iter().filter_map(public).collect();
    if let Some(last) = history
        .iter()
        .rposition(|(m, _)| m.role == ChatRole::Assistant)
    {
        // Providers refuse to go on after calls that lost their reasoning.
        let native = !reasoned && !in_flight(&history[last].1) && is_answered(&history[last..]);
        if !native {
            for (message, _) in &mut history[last..] {
                let mut parts = Vec::new();
                for part in message.content.parts() {
                    let part = match part {
                        ContentPart::ToolCall(call) => {
                            // Its item must not describe the text in its place.
                            parts.pop_if(|part| crate::reasoning::is_header(part));
                            ContentPart::Text(format!(
                                "[Snapshot tool call {}: {}({}). A call alone does not establish its outcome.]",
                                call.call_id, call.fn_name, call.fn_arguments))
                        }
                        ContentPart::ToolResponse(response) => ContentPart::Text(format!(
                            "[Snapshot tool response {}: {}]",
                            response.call_id, response.content
                        )),
                        part => part.clone(),
                    };
                    parts.push(part);
                }
                message.content = MessageContent::from_parts(parts);
                if message.role == ChatRole::Tool {
                    message.role = ChatRole::User;
                }
            }
        }
    }
    history
}

/// Whether each call of the first message has a result in the others.
fn is_answered<T>(round: &[(ChatMessage, T)]) -> bool {
    let has_result = |call: &&ToolCall| {
        let mut results = round.iter().flat_map(|(m, _)| m.content.tool_responses());
        results.any(|it| it.call_id == call.call_id)
    };
    round[0].0.content.tool_calls().iter().all(has_result)
}

type SharedContext = std::sync::Arc<std::sync::Mutex<Option<ActiveAskContext>>>;

fn context(map: &crate::InterruptMap, agent_id: &str) -> Option<SharedContext> {
    map.lock()
        .unwrap()
        .get(agent_id)
        .map(|entry| entry.ask_context.clone())
}

/// A message as an Ask gets it and, if that is cut, what readers see instead.
pub type Captured = (ChatMessage, Option<Value>);

/// Capture without signaling the receiver or acquiring its finalization lock.
pub(crate) fn capture(map: &crate::InterruptMap, agent_id: &str) -> Option<Vec<Captured>> {
    let context = context(map, agent_id)?;
    let (history, round, partial_text) = {
        let guard = context.lock().unwrap();
        let active = guard.as_ref()?;
        (
            active.history.clone(),
            active.round.clone(),
            active.partial_text.clone(),
        )
    };
    let stored = history.iter().skip(1).cloned();
    let stored = stored.map(|message| (message, ((), false)));
    // A reply of the turn itself is cut only as its row is stored.
    let live = round.into_iter().map(|message| (message, ((), true)));
    let rows = with_short_replies(stored.chain(live)).into_iter();
    let mut messages: Vec<_> = rows.map(|(captured, ())| captured).collect();
    if !partial_text.is_empty() {
        messages.push(shortened(ChatMessage::assistant(partial_text)));
    }
    Some(messages)
}

/// The public form of `rows`, stored ones of an idle agent. The Ask itself cuts
/// what old versions stored whole, except replies: it takes them for its own.
pub(crate) fn stored_history<T>(rows: Vec<(ChatMessage, T)>) -> Vec<(Captured, T)> {
    with_short_replies(rows.into_iter().map(|(message, metadata)| {
        let whole = crate::context::ingress::is_oversized(&message, usize::MAX);
        (message, (metadata, whole))
    }))
}

/// `public_history_with_metadata`, with the replies marked `true` cut.
fn with_short_replies<T>(
    rows: impl Iterator<Item = (ChatMessage, (T, bool))>,
) -> Vec<(Captured, T)> {
    public_rows(rows, |(_, cut)| *cut)
        .into_iter()
        .map(|(message, (metadata, cut))| match message.role {
            ChatRole::Assistant if cut => (shortened(message), metadata),
            _ => ((message, None), metadata),
        })
        .collect()
}

fn shortened(mut message: ChatMessage) -> Captured {
    let limit = crate::context::ingress::part_limit(usize::MAX);
    let whole = crate::history_projection::seen(&json!(message));
    let mut cut = false;
    for part in message.content.iter_mut() {
        if let ContentPart::Text(text) = part {
            // JSON escaping grows a byte to at most six.
            if text.len() > limit / 6 && json!(text).to_string().len() > limit {
                cut = true;
                let whole = text.len();
                text.truncate(text.floor_char_boundary(limit / 6));
                text.push_str(&format!(
                    "\n[Ask snapshot: cut here; the whole text has {whole} bytes.]"
                ));
            }
        }
    }
    (message, cut.then_some(whole))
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
    pub(crate) fn publish(&self, history: Arc<Vec<ChatMessage>>) {
        *self.0.lock().unwrap() = Some(ActiveAskContext {
            history,
            ..Default::default()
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
        assistant: &ChatMessage,
        calls: &[ToolCall],
        responses: &[ToolResponse],
        media: Option<ChatMessage>,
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
        let round = std::iter::once(assistant.clone())
            .chain(results)
            .chain(media)
            .collect();
        if let Some(context) = self.0.lock().unwrap().as_mut() {
            context.round = round;
            context.partial_text.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn captured(map: &crate::InterruptMap) -> Option<Vec<ChatMessage>> {
        let captured = capture(map, "receiver")?.into_iter();
        Some(captured.map(|(message, _)| message).collect())
    }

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
        previous.publish(Arc::new(vec![
            ChatMessage::system("first"),
            ChatMessage::user("old"),
        ]));
        assert!(captured(&map).is_none());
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
        publisher.publish(Arc::new(messages));
        publisher.text("partial public text");
        let frozen = captured(&map).unwrap();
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
            captured(&map).is_none(),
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
        let header = |typ| {
            let data = json!({"type":"openai_resp_item", "item":{"type":typ, "id":"item"}});
            ContentPart::from_custom(data, None)
        };
        let said = [header("message"), "looking".into()].into_iter();
        let called = calls.iter().cloned().map(ContentPart::ToolCall);
        let called = called.flat_map(|call| [header("function_call"), call]);
        let assistant = MessageContent::from_parts(said.chain(called).collect::<Vec<_>>());
        let assistant = ChatMessage::assistant(assistant);
        let publisher = Publisher::for_turn(&map, "receiver", None).unwrap();
        publisher.publish(Arc::new(vec![
            ChatMessage::system("identity"),
            ChatMessage::user("input"),
        ]));
        publisher.tools(
            &assistant,
            &calls,
            &[ToolResponse::new("known", "actual result")],
            None,
        );
        let view = captured(&map).unwrap();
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
        let headers = view[1].content.parts().iter();
        let headers: Vec<_> = headers.filter(|it| it.as_custom().is_some()).collect();
        assert_eq!(json!(headers), json!([header("message")]));
        assert_eq!(view[2].role, ChatRole::User);
        assert_eq!(view[3].role, ChatRole::User);
    }

    #[test]
    fn a_reply_in_flight_is_cut_like_a_stored_one() {
        let (map, _) = turn();
        let publisher = Publisher::for_turn(&map, "receiver", None).unwrap();
        let essay = "日本 \"quoted\"\n".repeat(8_000);
        let stored = ChatMessage::assistant(essay.as_str());
        publisher.publish(Arc::new(vec![ChatMessage::system("identity"), stored]));
        let texts = |at: usize| {
            let view = captured(&map).unwrap();
            assert_eq!(view[0].content.first_text(), Some(essay.as_str()));
            let parts = view[at].content.parts().iter();
            let texts = parts.filter_map(|part| part.as_text().map(str::to_owned));
            texts.collect::<Vec<_>>()
        };
        let cut = |text: &str| {
            let kept = text.split_once("\n[Ask snapshot: cut here").unwrap().0;
            assert!(essay.starts_with(kept) && !kept.is_empty());
            assert!(serde_json::to_string(text).unwrap().len() <= 64 * 1024);
        };
        publisher.text(&essay);
        cut(&texts(1)[0]);

        let call: ToolCall = serde_json::from_value(json!({
            "call_id": "one", "fn_name": "write_file", "fn_arguments": {"content": essay}
        }))
        .unwrap();
        let parts = vec![
            ContentPart::Text(essay.clone()),
            ContentPart::ToolCall(call.clone()),
        ];
        let assistant = ChatMessage::assistant(MessageContent::from_parts(parts));
        publisher.tools(&assistant, &[call], &[], None);
        let round = texts(1);
        cut(&round[0]);
        assert!(round[1].starts_with("[Snapshot tool call one: write_file("));
        assert!(round[1].contains("cut here") && round[1].len() < 64 * 1024);
    }

    #[test]
    fn a_republished_transcript_replaces_the_round_it_now_holds() {
        let (map, _) = turn();
        let call = |id: &str| -> ToolCall {
            serde_json::from_value(serde_json::json!({
                "call_id": id, "fn_name": "read_file", "fn_arguments": {}
            }))
            .unwrap()
        };
        let (first, second) = (ChatMessage::from(vec![call("one")]), call("two"));
        let result = ToolResponse::new("one", "first result");
        let publisher = Publisher::for_turn(&map, "receiver", None).unwrap();
        let mut transcript = vec![ChatMessage::system("identity"), ChatMessage::user("input")];
        publisher.publish(Arc::new(transcript.clone()));
        publisher.tools(&first, &[call("one")], std::slice::from_ref(&result), None);
        transcript.extend([first, result.into()]);
        publisher.publish(Arc::new(transcript));
        publisher.text("streamed before the call");
        let assistant = ChatMessage::from(vec![second.clone()]);
        publisher.tools(&assistant, &[second], &[], None);
        let view = captured(&map).unwrap();
        let json = serde_json::to_string(&view).unwrap();
        assert_eq!(view.len(), 5);
        assert_eq!(view[1].content.tool_calls().len(), 1);
        assert_eq!(json.matches("first result").count(), 1);
        assert!(json.contains("Snapshot tool call two") && json.contains("effects are unknown"));
        assert!(!json.contains("streamed before the call"));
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
                    ContentPart::from_custom(
                        serde_json::json!({"type":"openai_resp_item",
                            "item":{"type":"message", "id":"msg_1"}, "reasoning":1}),
                        None,
                    ),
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
        assert!(
            json.contains("msg_1"),
            "it names the public answer after it"
        );
        assert!(!json.contains("private"));
    }

    #[test]
    fn completed_tool_rounds_remain_native_unless_the_last_lost_its_reasoning() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "call_id":"complete", "fn_name":"read_file", "fn_arguments":{}
        }))
        .unwrap();
        let thought = ContentPart::ReasoningContent("private".into());
        let result = ChatMessage::from(ToolResponse::new("complete", "observed result"));
        let done = [
            ChatMessage::assistant("genuine public completion"),
            ChatMessage::user("new turn"),
        ];
        let bare = ChatMessage::from(vec![call.clone()]);
        let parts = vec![thought, ContentPart::ToolCall(call)];
        let reasoned = ChatMessage::assistant(MessageContent::from_parts(parts));
        for (rows, native) in [
            (vec![&bare, &result, &done[0], &done[1]], true),
            (vec![&reasoned, &result, &done[0], &done[1]], true),
            (vec![&bare, &result], true),
            (vec![&bare], false),
            (vec![&reasoned, &result], false),
        ] {
            let count = rows.len();
            let view = public_history_with_metadata(rows.into_iter().map(|it| (it.clone(), ())));
            assert_eq!(view.len(), count);
            assert_eq!(!view[0].0.content.tool_calls().is_empty(), native);
            if let Some((answer, ())) = view.get(1) {
                assert_eq!(answer.role == ChatRole::Tool, native);
                assert_eq!(!answer.content.tool_responses().is_empty(), native);
            }
        }
    }
}
