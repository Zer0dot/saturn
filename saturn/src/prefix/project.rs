//! History rows as one provider receives them.
use super::media::Blobs;
use crate::executor::{prepare_request_messages, replay_message};
use crate::provider_keys::ProviderName;
use crate::reasoning;
use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, Tool};

/// Everything but the rows that may decide a request's bytes.
#[derive(Debug, Clone, Copy)]
pub struct Wire<'a> {
    pub provider: Option<ProviderName>,
    pub model: &'a str,
    /// The destination; reasoning that another one issued is not sent to it.
    pub binding: Option<&'a str>,
}

impl Wire<'_> {
    /// How the user message that carries a runtime notice starts.
    pub(crate) const NOTICE_TAG: &'static str = "[runtime]";

    pub fn adapter(&self) -> Option<AdapterKind> {
        AdapterKind::from_model(self.model).ok()
    }
}

/// The messages to send for `rows`, whose first is the system prompt. Must
/// stay pure: no clock, settings, filesystem or token ratio.
pub fn project(rows: &[ChatMessage], wire: Wire<'_>, blobs: &Blobs) -> Vec<ChatMessage> {
    let mut messages = reasoning::for_destination(rows, wire.binding).into_owned();
    messages.iter_mut().for_each(|row| blobs.attach(row));
    prepare_request_messages(messages, wire.provider, wire.model)
}

/// What [`project`] sends for one row after the system prompt, its media and
/// cache marker aside; none when the row is not sent.
pub(crate) fn project_row(mut row: ChatMessage, wire: Wire<'_>) -> Option<ChatMessage> {
    reasoning::disown_foreign(&mut row, wire.binding);
    replay_message(row, wire.provider, wire.model)
}

/// The definitions as `wire` needs them.
pub fn project_tools(definitions: &[Tool], wire: Wire<'_>) -> Vec<Tool> {
    let mut tools = definitions.to_vec();
    if wire.adapter() == Some(AdapterKind::OpenAIResp) {
        // Optional tool arguments must not inherit Responses' strict default.
        for tool in &mut tools {
            tool.strict.get_or_insert(false);
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefix::media;
    use genai::chat::{ChatRole, ContentPart, MessageContent};

    #[test]
    fn the_cache_marker_goes_on_the_last_row_that_is_sent() {
        let reasoning = ContentPart::ReasoningContent("private reasoning".into());
        let messages = [
            ChatMessage::system("standing"),
            ChatMessage::user("question"),
            ChatMessage::assistant(MessageContent::from_parts(vec![reasoning])),
        ];
        let wire = Wire {
            provider: None,
            model: "claude-opus-4-8",
            binding: None,
        };
        let projected = project(&messages, wire, &Blobs::default());
        let last = projected.last().unwrap();
        assert_eq!(last.role, ChatRole::User);
        assert_eq!(last.content.first_text(), Some("question"));
        assert!(last.options.as_ref().unwrap().cache_control.is_some());
    }

    #[tokio::test]
    async fn stored_media_is_sent_as_its_original_part() {
        let pool = crate::test_support::pool().await;
        let image = ContentPart::from_binary_base64("image/png", "aGVsbG8=", None);
        let sent = [ChatMessage::system("standing"), ChatMessage::user(image)];
        let mut rows = sent.clone();
        for blob in media::detach(&mut rows[1]) {
            crate::db::put_media_blob(&pool, &blob).await.unwrap();
        }
        let blobs = Blobs::default();
        let blobs = Blobs::read(&pool, &blobs.unread(&rows)).await.unwrap();
        let wire = Wire {
            provider: Some(ProviderName::Anthropic),
            model: "claude-opus-4-8",
            binding: None,
        };
        let json = |messages: &[ChatMessage]| serde_json::to_string(messages).unwrap();
        let stored = json(&project(&rows, wire, &blobs));
        assert_eq!(stored, json(&project(&sent, wire, &Blobs::default())));
        assert!(stored.contains("aGVsbG8="), "{stored}");
    }

    #[test]
    fn only_responses_pins_an_unset_strict_flag() {
        let on = |model| Wire {
            provider: None,
            model,
            binding: None,
        };
        let definitions = [Tool::new("open"), Tool::new("pinned").with_strict(true)];
        for (model, expected) in [
            ("openai_resp::gpt-5.6", [Some(false), Some(true)]),
            ("claude-opus-4-8", [None, Some(true)]),
        ] {
            let tools = project_tools(&definitions, on(model));
            let strict: Vec<_> = tools.iter().map(|tool| tool.strict).collect();
            assert_eq!(strict, expected, "{model}");
        }

        let json = |tools: &[Tool]| serde_json::to_value(tools).unwrap();
        let builtin = crate::tools::get_tool_definitions();
        let sent = |model| project_tools(&builtin, on(model));
        assert_eq!(json(&sent("claude-opus-4-8")), json(&builtin));
        let mut responses = sent("openai_resp::gpt-5.6");
        for (tool, stored) in responses.iter_mut().zip(&builtin) {
            assert_eq!(tool.strict, Some(stored.strict.unwrap_or(false)));
            tool.strict = stored.strict;
        }
        assert_eq!(json(&responses), json(&builtin));
    }
}
