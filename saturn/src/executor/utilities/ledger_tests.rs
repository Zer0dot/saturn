//! The request-cost ledger against full recounts of the same transcript.
use super::{prepare_request_messages, replay_message};
use crate::context::ingress::{self, Archive, RequestTools};
use crate::context::{count_history_tokens, count_history_tokens_reaching, Cost, Transcript};
use crate::provider_keys::ProviderName;
use crate::reasoning::{bind, disown_foreign, for_destination};
use genai::chat::{CacheControl, ChatMessage, ContentPart, MessageContent, ToolCall, ToolResponse};
use proptest::prelude::*;

const BUDGETS: [usize; 3] = [120, 2_000, 200_000];
const PROVIDERS: [Option<ProviderName>; 5] = [
    None,
    Some(ProviderName::Anthropic),
    Some(ProviderName::DeepSeek),
    Some(ProviderName::Moonshot),
    Some(ProviderName::OpenAI),
];

const BINDINGS: [Option<&str>; 3] = [None, Some("a"), Some("b")];

fn provenance() -> ContentPart {
    ContentPart::from_custom(
        serde_json::json!({"type": "saturn_reasoning_provenance", "protocol": {
            "provider": ProviderName::Anthropic,
            "adapter": genai::adapter::AdapterKind::from_model("claude-sonnet-4-6").ok(),
        }}),
        None,
    )
}

fn message() -> impl Strategy<Value = ChatMessage> {
    let text = prop_oneof!["[a-z ]{0,16}", "[a-z \"\\\\\n雪]{40,400}"];
    // Users and rows some providers' replay drops, so drops sit between users.
    let kind = prop_oneof![2 => 0u8..12, 1 => Just(1u8), 1 => 9u8..12];
    let binding = prop::option::of(0..BINDINGS.len());
    let parts = (kind, text.clone(), text, any::<bool>(), binding);
    parts.prop_map(|(kind, a, b, cached, binding)| {
        let parts = |parts: Vec<ContentPart>| MessageContent::from_parts(parts);
        let mut message = match kind {
            0 => ChatMessage::system(a),
            1 => ChatMessage::user(a),
            2 => ChatMessage::assistant(a),
            3 => ChatMessage::assistant(parts(vec![
                ContentPart::ReasoningContent(a),
                ContentPart::Text(b),
            ])),
            4 => ChatMessage::from(vec![ToolCall {
                call_id: "call".into(),
                fn_name: "lookup".into(),
                fn_arguments: serde_json::json!({ "q": a }),
                thought_signatures: None,
            }]),
            5 => ChatMessage::from(ToolResponse::new("call", a)),
            6 => ChatMessage::user(parts(vec![
                ContentPart::Text(a),
                ContentPart::from_binary_base64("image/png", "aGk=", Some(b)),
            ])),
            7 => ChatMessage::assistant(parts(vec![
                ContentPart::Text(a),
                ContentPart::ThoughtSignature(b),
            ])),
            8 => ChatMessage::assistant(parts(vec![
                ContentPart::ReasoningContent(a),
                ContentPart::Text(b),
                provenance(),
            ])),
            9 => ChatMessage::assistant(ContentPart::ReasoningContent(a)),
            10 => ChatMessage::assistant(ContentPart::ThoughtSignature(a)),
            _ => ChatMessage::assistant(provenance()),
        };
        if let Some(binding) = binding {
            bind(&mut message, BINDINGS[binding]);
        }
        match cached {
            true => message.with_options(Some(CacheControl::Ephemeral)),
            false => message,
        }
    })
}

#[derive(Clone, Debug)]
enum Op {
    Push(ChatMessage),
    Set(usize, ChatMessage),
    Truncate(usize),
    Compact(Vec<ChatMessage>),
    Bound { budget: usize, history: bool },
    Request { provider: usize, budget: usize },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => message().prop_map(Op::Push),
        1 => (any::<usize>(), message()).prop_map(|(index, message)| Op::Set(index, message)),
        1 => any::<usize>().prop_map(Op::Truncate),
        1 => prop::collection::vec(message(), 0..4).prop_map(Op::Compact),
        1 => (0..BUDGETS.len(), any::<bool>())
            .prop_map(|(budget, history)| Op::Bound { budget: BUDGETS[budget], history }),
        2 => (0..PROVIDERS.len(), 0..BUDGETS.len())
            .prop_map(|(provider, budget)| Op::Request { provider, budget: BUDGETS[budget] }),
    ]
}

fn request_bytes(messages: &[ChatMessage], tools: &RequestTools) -> usize {
    let messages: usize = messages
        .iter()
        .map(|message| {
            let parts: usize = message
                .content
                .parts()
                .iter()
                .filter(|part| !matches!(part, ContentPart::Binary(_)))
                .map(|part| serde_json::to_vec(part).unwrap().len())
                .sum();
            parts + serde_json::to_vec(&message.options).unwrap().len()
        })
        .sum();
    messages + serde_json::to_vec(&tools.defs).unwrap().len()
}

/// The accounting of one request over `transcript`, and its full recount.
fn accounted(
    transcript: &mut Transcript,
    (provider, binding, model): (Option<ProviderName>, Option<&str>, &str),
    tools: &RequestTools,
    budget: usize,
) -> [String; 2] {
    let own = for_destination(transcript, binding).into_owned();
    let request = prepare_request_messages(own, provider, model);
    let expected = ingress::check_request_accounting(&request, tools, budget);
    let replay = |mut message| {
        disown_foreign(&mut message, binding);
        replay_message(message, provider, model)
    };
    let key = (provider, binding.map(str::to_owned));
    let actual = transcript.check_request(&request, key, replay, tools, budget);
    [format!("{actual:?}"), format!("{expected:?}")]
}

#[test]
fn another_destination_measures_every_row_again() {
    let reasoning = ContentPart::ReasoningContent("only its issuer reads this".into());
    let parts = vec![reasoning, ContentPart::Text("answer".into()), provenance()];
    let mut row = ChatMessage::assistant(MessageContent::from_parts(parts));
    bind(&mut row, Some("a"));
    let mut transcript = Transcript::default();
    transcript.extend([ChatMessage::system("standing"), row]);
    let [home, away, back] = ["a", "b", "a"].map(|binding| {
        let wire = (
            Some(ProviderName::Anthropic),
            Some(binding),
            "claude-sonnet-4-6",
        );
        let [actual, expected] = accounted(&mut transcript, wire, &RequestTools::NONE, 200_000);
        assert_eq!(actual, expected, "{binding}");
        actual
    });
    assert_eq!(home, back);
    assert_ne!(home, away);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Every edit keeps the ledger equal to a recount, and every fast path
    /// answers exactly what the full pass over the same messages answers.
    #[test]
    fn ledger_matches_full_recount_after_every_edit(
        first in message(),
        ops in prop::collection::vec(op(), 1..24),
        model in prop::sample::select(vec!["claude-sonnet-4-6", "deepseek-reasoner", "gpt-4o"]),
        tool in "[a-z_]{1,12}",
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let uploads = tempfile::tempdir().unwrap();
        let archive = Archive::Uploads(uploads.path().to_str().unwrap());
        let tool = genai::chat::Tool::new(tool);
        let tools = RequestTools::new(vec![tool.clone(), tool.clone()]).unwrap();
        let schema = crate::context::count_tokens(&serde_json::to_string(&tool).unwrap());
        prop_assert_eq!(ingress::tally([], &tools).tool_schema_tokens, 2 * schema);
        let mut transcript = runtime.block_on(Transcript::new(vec![first.clone()]));
        let mut plain = vec![first];
        for op in ops {
            match op {
                Op::Push(message) => {
                    plain.push(message.clone());
                    transcript.push(message);
                }
                Op::Set(index, message) => {
                    let index = index % plain.len();
                    plain[index] = message.clone();
                    let cost = Cost::of(&message);
                    transcript.set(index, message, cost);
                }
                Op::Truncate(len) => {
                    let len = 1 + len % plain.len();
                    plain.truncate(len);
                    runtime.block_on(transcript.edit(|messages| messages.truncate(len)));
                }
                Op::Compact(fresh) => {
                    plain.truncate(1);
                    plain.extend(fresh.clone());
                    runtime.block_on(transcript.edit(|messages| {
                        messages.truncate(1);
                        messages.extend(fresh);
                    }));
                }
                Op::Bound { budget, history: false } => {
                    let expected = ingress::bound_request(&mut plain, &tools, budget, Some(archive));
                    let actual = runtime.block_on(transcript.bound(&tools, budget, archive));
                    prop_assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                }
                Op::Bound { budget, history: true } => {
                    let mut history = plain.split_off(1);
                    let expected = ingress::bound_messages(&mut history, budget, Some(archive));
                    plain.extend(history);
                    let actual = runtime.block_on(transcript.bound_history(budget, archive));
                    prop_assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                }
                // The same rows for each destination in turn.
                Op::Request { provider, budget } => for binding in BINDINGS {
                    let wire = (PROVIDERS[provider], binding, model);
                    let [actual, expected] = accounted(&mut transcript, wire, &tools, budget);
                    prop_assert_eq!(actual, expected);
                }
            }
            prop_assert_eq!(
                serde_json::to_string(&*transcript).unwrap(),
                serde_json::to_string(&plain).unwrap()
            );
            let tokens = count_history_tokens(&plain);
            let totals = transcript.tally(&tools);
            prop_assert_eq!(totals.history_tokens, tokens);
            prop_assert_eq!(totals.bytes, request_bytes(&plain, &tools));
            for floor in [tokens / 2, tokens, tokens + 1, usize::MAX] {
                let (_, reached) =
                    runtime.block_on(count_history_tokens_reaching(plain.clone(), floor));
                prop_assert_eq!(reached, Some(tokens).filter(|tokens| *tokens >= floor));
            }
        }
    }
}

/// Every part fits on its own; only their sum overflows the byte bound.
#[tokio::test]
async fn parts_that_overflow_only_together_take_the_full_pass() {
    let uploads = tempfile::tempdir().unwrap();
    let archive = Archive::Uploads(uploads.path().to_str().unwrap());
    let budget = 200_000;
    for history in [false, true] {
        let mut plain = vec![ChatMessage::system("standing")];
        for index in 0..25 {
            let text = format!("{index} {}", "word ".repeat(9_000));
            assert!(serde_json::to_string(&text).unwrap().len() <= ingress::part_limit(budget));
            plain.push(ChatMessage::user(text));
        }
        assert!(request_bytes(&plain, &RequestTools::NONE) > ingress::request_text_limit(budget));
        let mut transcript = Transcript::new(plain.clone()).await;
        let (actual, expected) = if history {
            let mut rest = plain.split_off(1);
            let expected = ingress::bound_messages(&mut rest, budget, Some(archive));
            plain.extend(rest);
            let actual = transcript.bound_history(budget, archive).await;
            (format!("{actual:?}"), format!("{expected:?}"))
        } else {
            let tools = &RequestTools::NONE;
            let expected = ingress::bound_request(&mut plain, tools, budget, Some(archive));
            let actual = transcript.bound(tools, budget, archive).await;
            (format!("{actual:?}"), format!("{expected:?}"))
        };
        assert_eq!(actual, expected);
        assert!(plain[1]
            .content
            .first_text()
            .unwrap()
            .starts_with("[Bounded"));
        assert_eq!(
            serde_json::to_string(&*transcript).unwrap(),
            serde_json::to_string(&plain).unwrap()
        );
        let totals = transcript.tally(&RequestTools::NONE);
        assert_eq!(totals.history_tokens, count_history_tokens(&plain));
        assert_eq!(totals.bytes, request_bytes(&plain, &RequestTools::NONE));
    }
}

#[test]
fn tool_token_memo_stays_exact_past_its_capacity() {
    let tools: Vec<_> = (0..1100)
        .map(|index| genai::chat::Tool::new(format!("memo_capacity_{index}")))
        .collect();
    let recount = |tools: &[genai::chat::Tool]| -> usize {
        tools
            .iter()
            .map(|tool| crate::context::count_tokens(&serde_json::to_string(tool).unwrap()))
            .sum()
    };
    assert_eq!(
        crate::context::count_tools_def_tokens(&tools),
        recount(&tools)
    );
    assert_eq!(
        crate::context::count_tools_def_tokens(&tools[..1]),
        recount(&tools[..1])
    );
}
