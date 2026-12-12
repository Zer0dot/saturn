use super::super::{
    batch_already_answered, ensure_trailing_user, partial_turn_to_save, truncation_notice,
};
use super::*;
use crate::executor::message_builder::build_assistant_message_with_tools_and_reasoning;
use crate::provider_keys::ProviderName;
use genai::chat::{CacheControl, ToolCall};

#[test]
fn normalize_replayed_reasoning_echo_set_is_exactly_moonshot_and_deepseek() {
    // Cerebras-style providers 400 (`wrong_api_format`) on the echo;
    // Moonshot and DeepSeek 400 without it. Sweeps ProviderName::all()
    // so widening or narrowing of the exempt set fails here.
    let exempt = [ProviderName::Moonshot, ProviderName::DeepSeek];
    for provider in ProviderName::all().iter().map(|p| Some(*p)).chain([None]) {
        let msgs = vec![
            ChatMessage::user("hi"),
            build_assistant_message_with_tools_and_reasoning(
                "hello",
                Vec::new(),
                Some("thinking...".to_string()),
            ),
        ];
        let out = normalize_replayed_reasoning(msgs, provider, "gpt-4o");
        let expect_echo = provider.is_some_and(|p| exempt.contains(&p));
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[1].content.contains_reasoning_content(),
            expect_echo,
            "echo mismatch for {provider:?}"
        );
        assert_eq!(out[1].content.first_text(), Some("hello"));
    }
}

#[test]
fn normalize_replayed_reasoning_injects_empty_part_on_bare_assistant_for_deepseek() {
    // DeepSeek thinking mode 400s on ANY assistant message missing
    // reasoning_content once tools are present — compaction summaries and
    // turns inherited from a non-reasoning model arrive bare.
    let msgs = vec![
        ChatMessage::user("hi"),
        ChatMessage::assistant("summary of earlier turns"),
        truncation_notice(),
    ];
    let out = normalize_replayed_reasoning(msgs, Some(ProviderName::DeepSeek), "gpt-4o");
    assert_eq!(out.len(), 3);
    assert!(
        !out[0].content.contains_reasoning_content(),
        "user untouched"
    );
    assert!(out[1].content.contains_reasoning_content());
    assert!(out[1]
        .content
        .parts()
        .iter()
        .any(|p| matches!(p, ContentPart::ReasoningContent(r) if r.is_empty())));
    assert_eq!(
        out[1].content.first_text(),
        Some("summary of earlier turns")
    );
    assert!(
        !out[2].content.contains_reasoning_content(),
        "system role untouched"
    );
}

#[test]
fn normalize_replayed_reasoning_does_not_inject_for_moonshot() {
    // Moonshot only wants its own reasoning echoed; bare turns stay bare.
    let msgs = vec![ChatMessage::assistant("no reasoning here")];
    let out = normalize_replayed_reasoning(msgs, Some(ProviderName::Moonshot), "gpt-4o");
    assert!(!out[0].content.contains_reasoning_content());
}

#[test]
fn normalize_replayed_reasoning_treats_gateway_deepseek_as_deepseek() {
    // DeepSeek via an OpenAI-wire gateway (OpenRouter-style slug)
    // resolves provider OpenAI but still needs the DeepSeek contract:
    // echo kept and bare assistant messages gain the empty part.
    for model in [
        "openai::deepseek/deepseek-v4-pro",
        "openai::deepseek-chat",
        "openai::DeepSeek-V3",
    ] {
        let msgs = vec![
            build_assistant_message_with_tools_and_reasoning(
                "hello",
                Vec::new(),
                Some("thinking...".to_string()),
            ),
            ChatMessage::assistant("bare summary"),
        ];
        let out = normalize_replayed_reasoning(msgs, Some(ProviderName::OpenAI), model);
        assert!(
            out[0].content.contains_reasoning_content(),
            "echo kept for {model}"
        );
        assert!(
            out[1].content.contains_reasoning_content(),
            "injection for {model}"
        );
    }
}

#[test]
fn normalize_replayed_reasoning_still_strips_for_deepseek_distills() {
    // Distill hosts (Cerebras) 400 ON the echo — the contract
    // detection must not catch them.
    let msgs = vec![build_assistant_message_with_tools_and_reasoning(
        "hello",
        Vec::new(),
        Some("thinking...".to_string()),
    )];
    let out = normalize_replayed_reasoning(
        msgs,
        Some(ProviderName::OpenAI),
        "openai::deepseek-r1-distill-llama-70b",
    );
    assert!(!out[0].content.contains_reasoning_content());
}

#[test]
fn normalize_replayed_reasoning_keeps_existing_reasoning_intact_for_deepseek() {
    // Replayed reasoning must pass through unmodified — no second part.
    let msgs = vec![build_assistant_message_with_tools_and_reasoning(
        "hello",
        Vec::new(),
        Some("thinking...".to_string()),
    )];
    let out = normalize_replayed_reasoning(msgs, Some(ProviderName::DeepSeek), "gpt-4o");
    let reasoning: Vec<&str> = out[0]
        .content
        .parts()
        .iter()
        .filter_map(|p| match p {
            ContentPart::ReasoningContent(r) => Some(r.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, vec!["thinking..."]);
}

#[test]
fn normalize_replayed_reasoning_drops_reasoning_only_message() {
    let msgs = vec![
        build_assistant_message_with_tools_and_reasoning(
            "",
            Vec::new(),
            Some("only thinking".to_string()),
        ),
        ChatMessage::user("next"),
    ];
    let out = normalize_replayed_reasoning(msgs, None, "gpt-4o");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].role, ChatRole::User);
}

#[test]
fn normalize_replayed_reasoning_preserves_tool_calls() {
    let msgs = vec![build_assistant_message_with_tools_and_reasoning(
        "",
        vec![ToolCall {
            call_id: "call_1".to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({"command": "ls"}),
            thought_signatures: None,
        }],
        Some("thinking".to_string()),
    )];
    let out = normalize_replayed_reasoning(msgs, None, "gpt-4o");
    assert_eq!(out.len(), 1);
    assert!(!out[0].content.contains_reasoning_content());
    assert_eq!(out[0].content.tool_calls().len(), 1);
}

#[test]
fn normalize_replayed_reasoning_removes_all_parts_and_keeps_order() {
    let mut msg = build_assistant_message_with_tools_and_reasoning(
        "hello",
        vec![ToolCall {
            call_id: "call_1".to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({"command": "ls"}),
            thought_signatures: None,
        }],
        Some("first thought".to_string()),
    );
    msg.content
        .push(ContentPart::ReasoningContent("second thought".to_string()));
    let out = normalize_replayed_reasoning(vec![msg], None, "gpt-4o");
    assert!(!out[0].content.contains_reasoning_content());
    let parts = out[0].content.parts();
    assert_eq!(parts.len(), 2);
    assert!(matches!(&parts[0], ContentPart::Text(t) if t == "hello"));
    assert!(matches!(&parts[1], ContentPart::ToolCall(tc) if tc.call_id == "call_1"));
}

fn user_text(msg: &ChatMessage) -> String {
    msg.content
        .parts()
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn assistant_with_calls(ids: &[&str]) -> ChatMessage {
    ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_tool_calls(
            ids.iter()
                .map(|id| ToolCall {
                    call_id: id.to_string(),
                    fn_name: "bash".to_string(),
                    fn_arguments: serde_json::json!({}),
                    thought_signatures: None,
                })
                .collect(),
        ),
        options: None,
    }
}

fn tool_msg(pairs: &[(&str, &str)]) -> ChatMessage {
    build_tool_results_message(
        pairs
            .iter()
            .map(|(id, body)| ToolResponse::new(id.to_string(), body.to_string()))
            .collect(),
    )
}

fn response_ids(msg: &ChatMessage) -> Vec<String> {
    msg.content
        .parts()
        .iter()
        .filter_map(|p| match p {
            ContentPart::ToolResponse(tr) => Some(tr.call_id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn normalize_rehomes_interleaved_round_without_synthetics() {
    // A concurrent writer's row between a tool_use and its results must
    // not yield synthetics beside real results (dup ids: Anthropic 400).
    let mut msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("do it"),
        assistant_with_calls(&["call_1"]),
        ChatMessage::user("[notice] system prompt changed"),
        tool_msg(&[("call_1", "real result")]),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.moved, 1);
    assert_eq!(r.synthesized, 0, "real result exists — no synthetic");
    assert_eq!(r.deduped, 0);
    assert_eq!(r.orphaned, 0);
    // Round is adjacent again; the notice lands after it.
    assert_eq!(msgs.len(), 5);
    assert_eq!(msgs[2].role, ChatRole::Assistant);
    assert_eq!(msgs[3].role, ChatRole::Tool);
    assert_eq!(response_ids(&msgs[3]), vec!["call_1"]);
    assert!(matches!(
        msgs[3].content.parts().first(),
        Some(ContentPart::ToolResponse(tr)) if tr.content == "real result"
    ));
    assert_eq!(msgs[4].role, ChatRole::User);
    // Exactly one response for the id across the whole prompt.
    let total: usize = msgs.iter().map(|m| response_ids(m).len()).sum();
    assert_eq!(total, 1, "duplicate tool_result would 400");
}

#[test]
fn normalize_rescues_a_tool_round_split_by_force_truncation() {
    // Force-truncation drops a raw row prefix to fit the window, so it can
    // cut between a tool_use and its results — the surviving orphan would
    // 400 the very turn the truncation exists to make servable.
    let full = [
        ChatMessage::user("go"),
        assistant_with_calls(&["call_1"]),
        tool_msg(&[("call_1", "the result body")]),
        ChatMessage::user("next"),
    ];
    let mut msgs = full[2..].to_vec();

    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.orphaned, 1, "the widowed response must be reframed");
    assert!(
        msgs.iter().all(|m| m.role != ChatRole::Tool),
        "a tool message with no preceding tool_use is a 400"
    );
    // Reframed, not dropped: the work it recorded is still context.
    assert!(
        msgs.iter()
            .any(|m| m.role == ChatRole::User
                && format!("{:?}", m.content).contains("the result body")),
        "orphan content must survive as user text: {msgs:?}"
    );
}

#[test]
fn normalize_synthesizes_only_truly_missing_results() {
    let mut msgs = vec![
        ChatMessage::user("go"),
        assistant_with_calls(&["call_lost"]),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.synthesized, 1);
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[2].role, ChatRole::Tool);
    assert!(matches!(
        msgs[2].content.parts().first(),
        Some(ContentPart::ToolResponse(tr))
            if tr.call_id == "call_lost"
                && tr.content.contains("execution outcome is unknown")
                && tr.content.contains("Inspect the current state")
                && !tr.content.contains("You may retry")
    ));
}

#[test]
fn normalize_dedupes_duplicate_results_keeping_first() {
    let mut msgs = vec![
        assistant_with_calls(&["call_1"]),
        tool_msg(&[("call_1", "first")]),
        tool_msg(&[("call_1", "second copy")]),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.deduped, 1);
    assert_eq!(r.synthesized, 0);
    let all: Vec<String> = msgs.iter().flat_map(response_ids).collect();
    assert_eq!(all, vec!["call_1"], "one response must survive");
    assert!(matches!(
        msgs[1].content.parts().first(),
        Some(ContentPart::ToolResponse(tr)) if tr.content == "first"
    ));
}

#[test]
fn normalize_reframes_orphan_result_as_user_text() {
    // A compaction split that summarized away the tool_use leaves a
    // response the API rejects; keep its content as plain user text.
    let mut msgs = vec![
        ChatMessage::user("hi"),
        tool_msg(&[("call_gone", "stdout: 42")]),
        ChatMessage::assistant("later"),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.orphaned, 1);
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[1].role, ChatRole::User);
    assert!(matches!(
        msgs[1].content.parts().first(),
        Some(ContentPart::Text(t))
            if t.contains("summarized call") && t.contains("stdout: 42")
    ));
    let total: usize = msgs.iter().map(|m| response_ids(m).len()).sum();
    assert_eq!(total, 0, "orphan ToolResponse must not reach the API");
}

#[test]
fn normalize_is_noop_on_clean_history() {
    let mut msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("go"),
        assistant_with_calls(&["call_1"]),
        tool_msg(&[("call_1", "ok")]),
        ChatMessage::assistant("done"),
    ];
    let before = serde_json::to_string(&msgs).unwrap();
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r, ToolRoundRepairs::default());
    assert_eq!(serde_json::to_string(&msgs).unwrap(), before);
}

#[test]
fn normalize_merges_split_response_messages_in_call_order() {
    // In-memory rounds carry one Tool message per response; the round
    // must collapse to a single message ordered by the tool_call list.
    let mut msgs = vec![
        assistant_with_calls(&["call_a", "call_b"]),
        tool_msg(&[("call_b", "rb")]),
        tool_msg(&[("call_a", "ra")]),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.synthesized, 0);
    assert_eq!(msgs.len(), 2);
    assert_eq!(response_ids(&msgs[1]), vec!["call_a", "call_b"]);
}

#[test]
fn normalize_binds_repeated_ids_to_nearest_preceding_round() {
    // Moonshot-shaped ids repeat across rounds (`functions.bash:0` every
    // turn). Round 1 has a persisted hole (crash between assistant-row
    // and results-row); FIFO claiming would hand round 1 the response
    // that belongs to round 2. Round 2 must keep its own result.
    let mut msgs = vec![
        ChatMessage::user("go"),
        assistant_with_calls(&["functions.bash:0"]), // round 1: hole
        ChatMessage::assistant("intermediate"),
        assistant_with_calls(&["functions.bash:0"]), // round 2
        tool_msg(&[("functions.bash:0", "round 2 result")]),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.synthesized, 1, "only round 1's hole synthesizes");
    assert_eq!(r.deduped, 0);
    // Layout: user, A1, tool(synth), intermediate, A2, tool(real).
    assert_eq!(msgs.len(), 6);
    assert!(matches!(
        msgs[2].content.parts().first(),
        Some(ContentPart::ToolResponse(tr)) if tr.content.contains("execution outcome is unknown")
    ));
    assert!(
        matches!(
            msgs[5].content.parts().first(),
            Some(ContentPart::ToolResponse(tr)) if tr.content == "round 2 result"
        ),
        "round 2 keeps its own real result"
    );
}

#[test]
fn normalize_reframes_leading_stray_instead_of_forward_binding() {
    // A stray response whose round was summarized away, with its id
    // reused by a later round (Moonshot indices reset every turn), must
    // NOT bind forward — that would shadow the round's real result.
    let mut msgs = vec![
        tool_msg(&[("functions.bash:0", "stale result")]),
        ChatMessage::user("go again"),
        assistant_with_calls(&["functions.bash:0"]),
        tool_msg(&[("functions.bash:0", "real fresh result")]),
    ];
    let r = normalize_tool_rounds(&mut msgs);
    assert_eq!(r.orphaned, 1, "stray reframes as orphan text");
    assert_eq!(r.deduped, 0, "real result must not be dropped as dup");
    assert_eq!(r.synthesized, 0);
    assert_eq!(msgs.len(), 4);
    assert!(matches!(
        msgs[0].content.parts().first(),
        Some(ContentPart::Text(t)) if t.contains("stale result")
    ));
    assert!(
        matches!(
            msgs[3].content.parts().first(),
            Some(ContentPart::ToolResponse(tr)) if tr.content == "real fresh result"
        ),
        "the round keeps its own real result"
    );
}

#[test]
fn normalize_preserves_assistant_message_verbatim() {
    // The rebuild clones assistant rows wholesale: text + tool_calls +
    // reasoning + options (cache markers) must survive byte-identical.
    let mut assistant = build_assistant_message_with_tools_and_reasoning(
        "some text",
        vec![ToolCall {
            call_id: "call_1".to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({"command": "ls"}),
            thought_signatures: None,
        }],
        Some("thinking...".to_string()),
    );
    assistant.options = Some(CacheControl::Ephemeral.into());
    let before = serde_json::to_string(&assistant).unwrap();

    let mut msgs = vec![
        assistant,
        ChatMessage::user("interleaved"),
        tool_msg(&[("call_1", "ok")]),
    ];
    normalize_tool_rounds(&mut msgs);
    assert_eq!(serde_json::to_string(&msgs[0]).unwrap(), before);
}

#[test]
fn ensure_trailing_user_covers_assistant_and_system_tails() {
    // Assistant tail = the prefill 400 (e.g. [system, summary] after a
    // WholeReplace mid-turn compaction).
    let out = ensure_trailing_user(vec![
        ChatMessage::system("sys"),
        ChatMessage::assistant("[COMPACTED HISTORY] summary"),
    ]);
    assert_eq!(out.len(), 3);
    assert_eq!(out[2].role, ChatRole::User);

    let sys_only = ensure_trailing_user(vec![ChatMessage::system("sys")]);
    assert_eq!(sys_only.len(), 2);
    assert_eq!(sys_only[1].role, ChatRole::User);
}

#[test]
fn ensure_trailing_user_leaves_valid_tails_untouched() {
    let user_tail = vec![ChatMessage::system("s"), ChatMessage::user("q")];
    assert_eq!(ensure_trailing_user(user_tail.clone()).len(), 2);

    let tool_tail = vec![
        ChatMessage::system("s"),
        assistant_with_calls(&["c1"]),
        tool_msg(&[("c1", "ok")]),
    ];
    assert_eq!(ensure_trailing_user(tool_tail).len(), 3);

    assert!(ensure_trailing_user(Vec::new()).is_empty());
}

#[test]
fn batch_already_answered_only_for_completed_assistant_tail() {
    // Answered: trailing assistant with no pending tool_use → skip LLM.
    let answered = vec![
        ChatMessage::system("s"),
        ChatMessage::user("q"),
        ChatMessage::assistant("full answer"),
    ];
    assert!(batch_already_answered(&answered));

    // Pending tool round → the turn died mid-way, must continue.
    let pending = vec![
        ChatMessage::system("s"),
        ChatMessage::user("q"),
        assistant_with_calls(&["c1"]),
    ];
    assert!(!batch_already_answered(&pending));

    // Unanswered user tail → must run the LLM.
    let unanswered = vec![ChatMessage::system("s"), ChatMessage::user("q")];
    assert!(!batch_already_answered(&unanswered));

    // Tool-results tail → mid-round, must continue.
    let tool_tail = vec![
        ChatMessage::system("s"),
        assistant_with_calls(&["c1"]),
        tool_msg(&[("c1", "ok")]),
    ];
    assert!(!batch_already_answered(&tool_tail));

    assert!(!batch_already_answered(&[]));
}

#[test]
fn coalesce_merges_adjacent_user_turns() {
    // A priority message lands as a user turn right after the previous user
    // turn (agent produced no output before the interrupt). Merge them.
    let mut msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("first"),
        ChatMessage::user("priority"),
        ChatMessage::assistant("answer"),
    ];
    assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 1);
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[1].role, ChatRole::User);
    assert_eq!(user_text(&msgs[1]), "first|priority");
    assert_eq!(msgs[2].role, ChatRole::Assistant);
}

#[test]
fn coalesce_folds_three_then_is_noop_when_alternating() {
    let mut three = vec![
        ChatMessage::user("a"),
        ChatMessage::user("b"),
        ChatMessage::user("c"),
    ];
    assert_eq!(coalesce_consecutive_user_messages(&mut three), 2);
    assert_eq!(three.len(), 1);
    assert_eq!(user_text(&three[0]), "a|b|c");

    // An assistant turn between users (the common case: partial answer was
    // saved) leaves the history untouched.
    let mut alt = vec![
        ChatMessage::user("u1"),
        ChatMessage::assistant("a1"),
        ChatMessage::user("u2"),
    ];
    assert_eq!(coalesce_consecutive_user_messages(&mut alt), 0);
    assert_eq!(alt.len(), 3);
}

#[test]
fn coalesce_leaves_tool_result_turns_alone() {
    // assistant(tool_use) → tool(results) → user must not collapse: the
    // tool turn is role=Tool, so the trailing user turn stands on its own.
    let mut msgs = vec![
        ChatMessage::assistant("calling"),
        ChatMessage::from(ToolResponse::new("call_1", "result")),
        ChatMessage::user("next"),
    ];
    assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 0);
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[1].role, ChatRole::Tool);
}

#[test]
fn coalesce_matches_db_roundtripped_user_messages() {
    // History round-trips ChatMessage via serde (db::get_history_messages).
    // Coalesce only fires on ChatRole::User, so a role that didn't survive
    // the round-trip would silently no-op and reintroduce the bug.
    let roundtrip = |s: &str| -> ChatMessage {
        let json = serde_json::to_string(&ChatMessage::user(s)).unwrap();
        serde_json::from_str(&json).unwrap()
    };
    let m = roundtrip("From alice:\nmsg M");
    let p = roundtrip("From alice:\nmsg P");
    assert_eq!(m.role, ChatRole::User);
    assert_eq!(p.role, ChatRole::User);
    let mut msgs = vec![ChatMessage::system("sys"), m, p];
    assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 1);
    assert_eq!(msgs.len(), 2);
    assert_eq!(user_text(&msgs[1]), "From alice:\nmsg M|From alice:\nmsg P");
}

#[test]
fn partial_turn_to_save_decision() {
    use crate::interrupt::InterruptCause::*;

    // Silent merge with streamed text → save it as an assistant turn.
    let saved = partial_turn_to_save(PriorityMessage, "partial answer", "")
        .expect("priority + text must save");
    assert_eq!(saved.role, ChatRole::Assistant);
    assert!(saved
        .content
        .parts()
        .iter()
        .any(|p| matches!(p, ContentPart::Text(t) if t == "partial answer")));

    // Reasoning-only partial still saves (thinking attached, empty text).
    assert!(partial_turn_to_save(PriorityMessage, "", "thinking...").is_some());

    // Nothing streamed yet → nothing to save (coalesce handles alternation).
    assert!(partial_turn_to_save(PriorityMessage, "", "").is_none());

    // Non-silent causes never save here — the framing-notice path owns them.
    assert!(partial_turn_to_save(OperatorStop, "partial", "").is_none());
    assert!(partial_turn_to_save(Terminated, "partial", "").is_none());
}

#[test]
fn sanitize_call_id_passes_anthropic_compatible_ids_through() {
    assert_eq!(sanitize_call_id("toolu_01ABCxyz"), None);
    assert_eq!(sanitize_call_id("call_abc_123-def"), None);
    assert_eq!(sanitize_call_id("simple"), None);
}

#[test]
fn sanitize_call_id_rewrites_moonshot_shape() {
    // `functions.<name>:<index>` is the documented Moonshot/Kimi shape.
    // Anthropic's regex (`^[a-zA-Z0-9_-]+$`) rejects both `.` and `:`.
    let out = sanitize_call_id("functions.search:0").expect("moonshot-shape id must be rewritten");
    assert!(out.starts_with("id_"), "got: {out}");
    // Match the Anthropic regex character set.
    assert!(
        out.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "rewrite must satisfy Anthropic's regex; got: {out}"
    );
}

#[test]
fn sanitize_call_id_is_deterministic() {
    // ToolCall and its matching ToolResponse (same raw id) must rewrite
    // to the same new id so the pair stays balanced.
    let a = sanitize_call_id("functions.search:0").unwrap();
    let b = sanitize_call_id("functions.search:0").unwrap();
    assert_eq!(a, b);
}

#[test]
fn sanitize_call_id_rewrites_empty_string() {
    // Empty id is also outside the regex (which requires `+`, not `*`).
    // Defensive: rewrite rather than pass through.
    assert!(sanitize_call_id("").is_some());
}

#[test]
fn sanitize_tool_call_ids_balances_call_and_response_pair() {
    // Stored assistant message with a Moonshot-shape ToolCall + matching
    // tool ToolResponse. After sanitization both ids must equal, or
    // Anthropic rejects the next turn for unmatched tool_use/tool_result.
    let raw_id = "functions.bash:0";
    let assistant = ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_tool_calls(vec![ToolCall {
            call_id: raw_id.to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({"command": "ls"}),
            thought_signatures: None,
        }]),
        options: None,
    };
    let tool = ChatMessage {
        role: ChatRole::Tool,
        content: MessageContent::from_tool_responses(vec![ToolResponse::new(
            raw_id.to_string(),
            serde_json::json!({"stdout": "file.txt"}).to_string(),
        )]),
        options: None,
    };
    let mut messages = vec![assistant, tool];
    let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, true);
    assert_eq!(rewrites, 2, "one ToolCall + one ToolResponse rewritten");

    let new_call_id = match &messages[0].content.parts()[0] {
        ContentPart::ToolCall(tc) => tc.call_id.clone(),
        _ => panic!("expected ToolCall"),
    };
    let new_response_id = match &messages[1].content.parts()[0] {
        ContentPart::ToolResponse(tr) => tr.call_id.clone(),
        _ => panic!("expected ToolResponse"),
    };
    assert_eq!(
        new_call_id, new_response_id,
        "ToolCall.call_id and ToolResponse.call_id must rewrite to the same value to stay paired",
    );
    assert!(new_call_id.starts_with("id_"));
    assert_ne!(new_call_id, raw_id);
}

#[test]
fn sanitize_tool_call_ids_skips_non_anthropic_target() {
    // Kimi-shaped id must be untouched (no rewrite counted, no log)
    // when target provider isn't Anthropic — Kimi accepts its own shapes.
    let raw_id = "functions.bash:0";
    let assistant = ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_tool_calls(vec![ToolCall {
            call_id: raw_id.to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({"command": "ls"}),
            thought_signatures: None,
        }]),
        options: None,
    };
    let mut messages = vec![assistant];
    let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, false);
    assert_eq!(rewrites, 0, "non-Anthropic target must not rewrite");
    match &messages[0].content.parts()[0] {
        ContentPart::ToolCall(tc) => {
            assert_eq!(
                tc.call_id, raw_id,
                "id left untouched for a non-Anthropic target"
            )
        }
        _ => panic!("expected ToolCall"),
    }
}

#[test]
fn sanitize_tool_call_ids_is_noop_on_clean_history() {
    let assistant = ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_tool_calls(vec![ToolCall {
            call_id: "toolu_01ABCxyz".to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        }]),
        options: None,
    };
    let tool = ChatMessage {
        role: ChatRole::Tool,
        content: MessageContent::from_tool_responses(vec![ToolResponse::new(
            "toolu_01ABCxyz".to_string(),
            "{}".to_string(),
        )]),
        options: None,
    };
    let mut messages = vec![assistant, tool];
    assert_eq!(sanitize_tool_call_ids_for_provider(&mut messages, true), 0);
    // Ids unchanged.
    match &messages[0].content.parts()[0] {
        ContentPart::ToolCall(tc) => assert_eq!(tc.call_id, "toolu_01ABCxyz"),
        _ => panic!("expected ToolCall"),
    };
}

#[test]
fn replay_reuses_payloads_and_preserves_first_options_across_a_user_burst() {
    let mut messages: Vec<_> = (0..256)
        .map(|i| ChatMessage::user(format!("user-{i}")))
        .collect();
    messages[0].options = Some(CacheControl::Ephemeral.into());
    let allocations: Vec<_> = messages
        .iter()
        .map(|m| m.content.first_text().unwrap().as_ptr())
        .collect();
    messages.push(ChatMessage::assistant("separator"));
    messages.push(ChatMessage::user("next"));
    assert_eq!(normalize_tool_rounds(&mut messages).total(), 0);
    assert_eq!(coalesce_consecutive_user_messages(&mut messages), 255);
    assert_eq!(messages.len(), 3);
    assert!(messages[0].options.is_some());
    assert_eq!(messages[0].content.len(), 256);
    for (i, text) in messages[0].content.texts().into_iter().enumerate() {
        assert_eq!(text, format!("user-{i}"));
        assert_eq!(text.as_ptr(), allocations[i]);
    }
    assert_eq!(messages[1].content.first_text(), Some("separator"));
    assert_eq!(messages[2].content.first_text(), Some("next"));
}

#[test]
fn repeated_rounds_bind_results_in_order_and_keep_only_first_duplicate() {
    let mut messages = vec![tool_msg(&[("same", "old"), ("unrelated", "other")])];
    for i in 0..128 {
        messages.push(assistant_with_calls(&["same"]));
        messages.push(tool_msg(&[
            ("same", &format!("result-{i}")),
            ("same", "duplicate"),
        ]));
    }
    assert_eq!(
        normalize_tool_rounds(&mut messages),
        ToolRoundRepairs {
            deduped: 128,
            orphaned: 2,
            ..Default::default()
        }
    );
    assert_eq!(messages.len(), 257);
    assert_eq!(
        user_text(&messages[0]),
        "[tool result from a summarized call: old]\n[tool result from a summarized call: other]"
    );
    for (i, round) in messages[1..].chunks_exact(2).enumerate() {
        assert_eq!(round[0].role, ChatRole::Assistant);
        assert!(
            matches!(round[1].content.parts().as_slice(), [ContentPart::ToolResponse(tr)] if tr.content == format!("result-{i}"))
        );
    }
}
