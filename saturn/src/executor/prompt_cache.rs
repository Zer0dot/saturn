use genai::adapter::AdapterKind;
use genai::chat::{CacheControl, ChatMessage, ChatOptions, ChatRole, Usage};

pub(crate) fn with_cache_breakpoints(mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    for message in &mut messages {
        if let Some(options) = &mut message.options {
            options.cache_control = None;
        }
    }
    // Keep earlier write boundaries eligible after history grows, within four.
    let mut indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| {
            matches!(message.role, ChatRole::User | ChatRole::Tool) && !message.content.is_empty()
        })
        .take(3)
        .map(|(index, _)| index)
        .collect();
    if let Some(index) = messages
        .iter()
        .position(|message| message.role == ChatRole::System && !message.content.is_empty())
    {
        indices.push(index);
    }
    for index in indices {
        messages[index]
            .options
            .get_or_insert_default()
            .cache_control = Some(CacheControl::Ephemeral);
    }
    messages
}

pub(super) fn with_affinity(
    mut options: ChatOptions,
    model: &str,
    endpoint: Option<&str>,
    identity: &str,
) -> ChatOptions {
    if !matches!(
        AdapterKind::from_model(model),
        Ok(AdapterKind::OpenAI | AdapterKind::OpenAIResp)
    ) {
        return options;
    }
    let codex = endpoint.is_some_and(|endpoint| {
        endpoint.trim_end_matches('/') == crate::codex_oauth::BASE_URL.trim_end_matches('/')
    });
    let public = endpoint.is_none_or(|endpoint| {
        reqwest::Url::parse(endpoint).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("api.openai.com")
                && url.port_or_known_default() == Some(443)
        })
    });
    if codex || public {
        options.prompt_cache_key = Some(identity.to_owned());
    }
    if codex {
        options
            .extra_headers
            .get_or_insert_default()
            .merge(("session-id", identity));
    }
    options
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CacheUsage {
    pub read_tokens: Option<i32>,
    pub write_tokens: Option<i32>,
}

impl CacheUsage {
    pub fn from_usage(usage: &Usage) -> Self {
        let details = usage.prompt_tokens_details.as_ref();
        Self {
            read_tokens: details.and_then(|details| details.cached_tokens),
            write_tokens: details.and_then(|details| details.cache_creation_tokens),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{MessageContent, PromptTokensDetails, ToolResponse};

    fn marked(messages: &[ChatMessage]) -> Vec<usize> {
        messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                message
                    .options
                    .as_ref()
                    .and_then(|options| options.cache_control.as_ref())
                    .map(|_| index)
            })
            .collect()
    }

    #[test]
    fn growth_retains_previous_write_boundaries_without_mutating_history() {
        let mut history = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("question"),
        ];
        assert_eq!(marked(&with_cache_breakpoints(history.clone())), vec![0, 1]);
        history.push(ChatMessage::assistant("answer"));
        history.push(ChatMessage::user("follow up"));
        assert_eq!(
            marked(&with_cache_breakpoints(history.clone())),
            vec![0, 1, 3]
        );
        history.push(ChatMessage::assistant("another answer"));
        history.push(ChatMessage::tool(vec![ToolResponse::new("call", "result")]));
        assert_eq!(
            marked(&with_cache_breakpoints(history.clone())),
            vec![0, 1, 3, 5]
        );
        assert!(marked(&history).is_empty());
    }

    #[test]
    fn long_tool_histories_and_repeated_projection_never_exceed_four() {
        let mut history = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("question"),
        ];
        for round in 0..30 {
            history.push(ChatMessage::assistant("tool call"));
            history.push(ChatMessage::tool(vec![ToolResponse::new(
                format!("call-{round}"),
                "result",
            )]));
        }
        let first = with_cache_breakpoints(history);
        assert_eq!(marked(&first), vec![0, 57, 59, 61]);
        let second = with_cache_breakpoints(first.clone());
        assert_eq!(marked(&first), marked(&second));
    }

    #[test]
    fn compaction_and_empty_messages_use_only_present_cacheable_boundaries() {
        let history = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("summary"),
            ChatMessage {
                role: ChatRole::Assistant,
                content: MessageContent::default(),
                options: None,
            },
        ];
        assert_eq!(marked(&with_cache_breakpoints(history)), vec![0, 1]);
        assert!(with_cache_breakpoints(Vec::new()).is_empty());
    }

    #[test]
    fn cache_affinity_is_stable_and_scoped_to_official_openai_endpoints() {
        for model in ["gpt-5.5", "openai_resp::gpt-5.6"] {
            for endpoint in [None, Some("https://api.openai.com/v1/")] {
                let options = with_affinity(ChatOptions::default(), model, endpoint, "agent-1");
                assert_eq!(options.prompt_cache_key.as_deref(), Some("agent-1"));
                assert!(options.extra_headers.is_none());
            }
            for endpoint in [
                "https://foreign.example/v1/",
                "https://api.openai.com.attacker.example/v1/",
                "http://api.openai.com/v1/",
            ] {
                let options =
                    with_affinity(ChatOptions::default(), model, Some(endpoint), "agent-1");
                assert!(options.prompt_cache_key.is_none());
                assert!(options.extra_headers.is_none());
            }
        }
        let options = with_affinity(ChatOptions::default(), "claude-opus-4-8", None, "agent-1");
        assert!(options.prompt_cache_key.is_none());
    }

    #[test]
    fn codex_affinity_preserves_other_options_and_omits_public_explicit_policy() {
        let options = ChatOptions::default()
            .with_extra_headers(("existing", "value"))
            .with_extra_body(serde_json::json!({"store": false}));
        let options = with_affinity(
            options,
            "openai_resp::gpt-5.5",
            Some(crate::codex_oauth::BASE_URL),
            "agent-1",
        );
        assert_eq!(options.prompt_cache_key.as_deref(), Some("agent-1"));
        let headers = options.extra_headers.unwrap();
        assert!(headers
            .iter()
            .any(|(name, value)| name == "session-id" && value == "agent-1"));
        assert!(headers
            .iter()
            .any(|(name, value)| name == "existing" && value == "value"));
        assert_eq!(
            options.extra_body.unwrap(),
            serde_json::json!({"store": false})
        );
        assert!(options.cache_control.is_none());
    }

    #[test]
    fn claude_subscription_framing_keeps_the_static_boundary_and_marker_limit() {
        let history = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("question"),
            ChatMessage::assistant("answer"),
            ChatMessage::user("follow up"),
            ChatMessage::tool(vec![ToolResponse::new("call", "result")]),
        ];
        let mut request = genai::chat::ChatRequest::new(with_cache_breakpoints(history));
        let mut options = ChatOptions::default();
        let systems = &options.extra_body.as_ref().unwrap()["system"];
        assert_eq!(systems.as_array().unwrap().len(), 2);
        assert!(systems[0].get("cache_control").is_none());
        assert_eq!(systems[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(marked(&request.messages).len(), 4);
    }

    #[tokio::test]
    async fn openai_tool_continuation_retains_lookup_and_write_boundaries_on_the_wire() {
        use futures::StreamExt;
        use genai::chat::{ChatRequest, ChatStreamEvent, ToolCall};
        use genai::resolver::{AuthData, Endpoint};
        use genai::{Client, ModelIden, ServiceTarget};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = concat!(
            "event: response.completed\ndata: ",
            r#"{"type":"response.completed","response":{"id":"r1","status":"completed","model":"gpt-5.6","output":[],"usage":{"input_tokens":1200,"output_tokens":1,"total_tokens":1201,"input_tokens_details":{"cached_tokens":0}}}}"#,
            "\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .expect(2)
            .mount(&server)
            .await;
        let target = ServiceTarget {
            model: ModelIden::new(AdapterKind::OpenAIResp, "gpt-5.6"),
            endpoint: Endpoint::from_static("https://api.openai.com/v1/"),
            // Keep the official wire dialect but send only to the local fake.
            auth: AuthData::RequestOverride {
                url: format!("{}/responses", server.uri()),
                headers: genai::Headers::from(("content-type", "application/json")),
            },
        };
        let options = with_affinity(
            ChatOptions::default().with_capture_usage(true),
            "openai_resp::gpt-5.6",
            None,
            "agent-1",
        );
        let client = Client::new().unwrap();
        let mut history = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("question"),
        ];
        for continuation in [false, true] {
            if continuation {
                history.push(ChatMessage::assistant(vec![ToolCall {
                    call_id: "call-1".into(),
                    fn_name: "lookup".into(),
                    fn_arguments: serde_json::json!({}),
                    thought_signatures: None,
                }]));
                history.push(ChatMessage::tool(vec![ToolResponse::new(
                    "call-1", "result",
                )]));
            }
            let request = ChatRequest::new(super::super::utilities::prepare_request_messages(
                history.clone(),
                None,
                "openai_resp::gpt-5.6",
            ));
            let mut stream = client
                .exec_chat_stream(target.clone(), request, Some(&options))
                .await
                .unwrap()
                .stream;
            let mut observed = None;
            while let Some(event) = stream.next().await {
                if let ChatStreamEvent::End(end) = event.unwrap() {
                    observed = end
                        .captured_usage
                        .map(|usage| CacheUsage::from_usage(&usage));
                }
            }
            assert_eq!(observed.unwrap().read_tokens, Some(0));
        }
        let requests = server.received_requests().await.unwrap();
        let first: serde_json::Value = requests[0].body_json().unwrap();
        let second: serde_json::Value = requests[1].body_json().unwrap();
        assert_eq!(second["prompt_cache_key"], "agent-1");
        assert_eq!(second["prompt_cache_options"]["mode"], "explicit");
        assert_eq!(first["input"][1], second["input"][1]);
        assert_eq!(
            second["input"][1]["content"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        let result = second["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(
            result["output"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
    }

    #[test]
    fn usage_does_not_conflate_missing_counters_with_zero_hits() {
        assert_eq!(
            CacheUsage::from_usage(&Usage::default()),
            CacheUsage {
                read_tokens: None,
                write_tokens: None
            }
        );
        let usage = Usage {
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(0),
                cache_creation_tokens: Some(42),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            CacheUsage::from_usage(&usage),
            CacheUsage {
                read_tokens: Some(0),
                write_tokens: Some(42)
            }
        );
    }
}
