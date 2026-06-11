//! Tail-preserving compaction. Spec:
//! `(private notes)`.
//!
//! Coverage groups:
//!   - `pick_tail_split` returns a usable split index when the history is
//!     large enough and the pre-tail is meaningful.
//!   - `pick_tail_split` walks back over `ChatRole::Tool` rows so the tail
//!     never starts with a tool response orphaned from its `Assistant`
//!     `ToolCall`.
//!   - `pick_tail_split` returns `None` when the tail target covers the whole
//!     history (nothing left to summarize) or when the pre-tail is below the
//!     min-pretail floor.
//!   - `replace_history_prefix_with_summary` keeps the tail rows verbatim
//!     with their original `from_label`/`created_at` and lands the summary at
//!     the front of the resulting history view.

use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};
use saturn::context::{
    format_summary_message, pick_compaction_strategy, pick_tail_split, CompactionStrategy,
};
use saturn::db;

mod common;

use common::test_pool;

fn user_msg(text: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::User,
        content: MessageContent::from_text(text),
        options: None,
    }
}

fn assistant_text(text: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_text(text),
        options: None,
    }
}

fn assistant_tool_call(call_id: &str, fn_name: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_tool_calls(vec![ToolCall {
            call_id: call_id.into(),
            fn_name: fn_name.into(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        }]),
        options: None,
    }
}

fn tool_response(call_id: &str, body: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::Tool,
        content: MessageContent::from_tool_responses(vec![ToolResponse::new(
            call_id.to_string(),
            body.to_string(),
        )]),
        options: None,
    }
}

/// Produces ~`approx_tokens` of unique text. `cl100k_base` tokenizes ASCII
/// words roughly 1 token per word, so repeating a fixed phrase gets us close.
fn padding(approx_tokens: usize) -> String {
    let word = "lorem ";
    word.repeat(approx_tokens)
}

#[test]
fn pick_tail_split_returns_some_when_pretail_is_summarizable() {
    let history = vec![
        user_msg(&padding(10_000)),
        assistant_text(&padding(10_000)),
        user_msg(&padding(10_000)),
        assistant_text(&padding(10_000)),
        user_msg("recent question"),
        assistant_text("recent answer"),
    ];

    let split = pick_tail_split(&history, 1_000).expect("should split");
    assert!(split > 0, "summary needs something to summarize");
    assert!(split < history.len(), "tail can't be empty");
    // Tail must include the last assistant turn — it's a few-token answer that
    // alone is well under the 1000-token target.
    assert!(split <= history.len() - 1);
}

#[test]
fn pick_tail_split_returns_none_when_history_fits_in_tail() {
    // Whole history is small — every message in the tail target, nothing to
    // summarize.
    let history = vec![user_msg("tiny"), assistant_text("tiny answer")];
    assert!(pick_tail_split(&history, 100_000).is_none());
}

#[test]
fn pick_tail_split_returns_none_when_pretail_below_floor() {
    // Pre-tail is below the 4K-token MIN_PRETAIL_TOKENS floor — summarizing
    // buys nothing.
    let history = vec![
        user_msg(&padding(500)),
        assistant_text(&padding(500)),
        user_msg("recent"),
        assistant_text("recent answer"),
    ];
    assert!(pick_tail_split(&history, 200).is_none());
}

#[test]
fn pick_tail_split_walks_back_over_tool_response() {
    // Construct: [big_pretail, Assistant(tool_calls), Tool(response), Assistant(text)].
    // With a small tail target the naive cut lands on the Tool response;
    // walk-back must pull the boundary back to the Assistant-with-tool_calls
    // so the tail starts at a complete tool round (Assistant, Tool, ...).
    let history = vec![
        user_msg(&padding(5_000)),
        assistant_text(&padding(5_000)),
        user_msg(&padding(5_000)),
        assistant_tool_call("call_1", "bash"),
        tool_response("call_1", "stdout: hi"),
        assistant_text("final answer"),
    ];

    let split = pick_tail_split(&history, 50).expect("should split");
    // The split index points at the first row of the tail. That row must NOT
    // be a Tool response — otherwise the tool round is split.
    assert_ne!(
        history[split].role,
        ChatRole::Tool,
        "tail must not start with a Tool response (orphaned from its ToolCall)"
    );
    // Confirm the Assistant-with-tool_calls is at-or-before the split, so the
    // tool round is intact inside the tail.
    let tool_call_idx = history
        .iter()
        .position(|m| {
            m.content
                .parts()
                .iter()
                .any(|p| matches!(p, ContentPart::ToolCall(_)))
        })
        .unwrap();
    assert!(
        split <= tool_call_idx,
        "tail must include the Assistant(tool_calls) at idx {tool_call_idx}; got split={split}",
    );
}

#[tokio::test]
async fn replace_history_prefix_with_summary_keeps_tail_verbatim() {
    // Lock the DB-op contract: after prefix-replace, the agent's history view
    // is [summary, ...tail], where each tail row's `from_label` and
    // `created_at` survive verbatim. This is the persistence half of the
    // tail-preservation feature; pure logic above tests the picker half.
    let pool = test_pool().await;
    let agent = db::create_agent(
        &pool,
        "compact-tail",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();

    // Seed 5 rows; we'll keep the last 2 as the tail.
    let msgs = [
        ("user", user_msg("u1")),
        ("self", assistant_text("a1")),
        ("user", user_msg("u2")),
        ("self", assistant_text("a2")),
        ("self", assistant_text("a3-final")),
    ];
    for (label, m) in &msgs {
        db::append_history_message(&pool, &agent.id, m, None, Some(label))
            .await
            .unwrap();
    }

    let rowids = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    assert_eq!(rowids.len(), 5);
    let tail_start_rowid = rowids[3];

    let summary = assistant_text("[COMPACTED HISTORY] summary text");
    db::replace_history_prefix_with_summary(&pool, &agent.id, &summary, tail_start_rowid)
        .await
        .unwrap();

    let view = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(view.len(), 3, "expected [summary, a2, a3-final]");
    assert_eq!(view[0].role, ChatRole::Assistant);
    assert!(matches!(
        view[0].content.parts().first(),
        Some(ContentPart::Text(t)) if t.contains("summary text")
    ));
    // Tail rows preserved.
    assert!(matches!(
        view[1].content.parts().first(),
        Some(ContentPart::Text(t)) if t == "a2"
    ));
    assert!(matches!(
        view[2].content.parts().first(),
        Some(ContentPart::Text(t)) if t == "a3-final"
    ));

    // Pre-tail rows are gone; only summary + 2 tail rows remain.
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&agent.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 3);
}

// =============================================================================
// Strategy + format helpers — these isolate the fork-vs-skip-vs-prefix decision
// from the LLM call so we can lock the load-bearing behaviors without mocking.
// =============================================================================

#[test]
fn strategy_skip_on_empty_history() {
    assert_eq!(
        pick_compaction_strategy(&[], 30_000, false),
        CompactionStrategy::Skip
    );
}

#[test]
fn strategy_whole_replace_for_fork_even_with_large_history() {
    // Forks always whole-replace regardless of tail_tokens — the tail-preserving
    // path can't reach across the inherited/own boundary safely. Locks the
    // is_fork short-circuit.
    let history = vec![
        user_msg(&padding(10_000)),
        assistant_text(&padding(10_000)),
        user_msg(&padding(10_000)),
        assistant_text("recent"),
    ];
    assert_eq!(
        pick_compaction_strategy(&history, 30_000, true),
        CompactionStrategy::WholeReplace
    );
}

#[test]
fn strategy_whole_replace_when_tail_tokens_zero() {
    // Operator-disabled tail-preservation must degrade to whole-replace, not
    // silently skip — otherwise a non-trivial history that trips the threshold
    // never gets compacted.
    let history = vec![
        user_msg(&padding(10_000)),
        assistant_text(&padding(10_000)),
        user_msg("recent"),
    ];
    assert_eq!(
        pick_compaction_strategy(&history, 0, false),
        CompactionStrategy::WholeReplace
    );
}

#[test]
fn strategy_whole_replace_when_pretail_below_floor() {
    // History too small for a useful summary → fall through to whole-replace,
    // not skip. (If the caller invoked compaction the threshold tripped; we
    // need to free *something*.)
    let history = vec![
        user_msg(&padding(500)),
        assistant_text(&padding(500)),
        user_msg("recent"),
    ];
    assert_eq!(
        pick_compaction_strategy(&history, 200, false),
        CompactionStrategy::WholeReplace
    );
}

#[test]
fn strategy_prefix_keep_tail_for_persistent_summarizable_history() {
    let history = vec![
        user_msg(&padding(10_000)),
        assistant_text(&padding(10_000)),
        user_msg(&padding(10_000)),
        assistant_text("recent answer"),
    ];
    match pick_compaction_strategy(&history, 1_000, false) {
        CompactionStrategy::PrefixKeepTail { split } => {
            assert!(split > 0 && split < history.len());
        }
        other => panic!("expected PrefixKeepTail, got {other:?}"),
    }
}

#[test]
fn summary_banner_carries_pretail_token_count() {
    // Banner must reflect only the prefix that was summarized, not the full
    // pre-compaction history — otherwise the agent reads its own history and
    // gets the wrong number for how much was actually compressed.
    let msg = format_summary_message(12_345, "summary body here");
    let text = match msg.content.parts().first() {
        Some(ContentPart::Text(t)) => t.clone(),
        _ => panic!("expected text part"),
    };
    assert!(
        text.contains("12345 tokens compressed"),
        "banner must name the pre-tail token count; got: {text}"
    );
    assert!(text.contains("summary body here"));
}

#[tokio::test]
async fn summary_sorts_before_tail_under_created_at_order() {
    // The public `GET /agents/:id/history` endpoint orders by `created_at`,
    // not rowid. Tail rows preserve their original timestamps; if the summary
    // got `now()` it would sort AFTER the tail under ASC and the API view
    // would put the summary at the end of history. Lock the fix: summary's
    // created_at is min(tail.created_at) - 1.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "ts-order", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for m in &[
        user_msg("u1"),
        assistant_text("a1"),
        user_msg("u2"),
        assistant_text("a2"),
    ] {
        db::append_history_message(&pool, &agent.id, m, None, Some("user"))
            .await
            .unwrap();
    }

    let rowids = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    let tail_start = rowids[2];

    // Snapshot tail's earliest created_at BEFORE compaction.
    let earliest_tail_ts: i64 = sqlx::query_scalar(
        "SELECT MIN(created_at) FROM agent_history WHERE agent_id = ? AND rowid >= ?",
    )
    .bind(&agent.id)
    .bind(tail_start)
    .fetch_one(&pool)
    .await
    .unwrap();

    db::replace_history_prefix_with_summary(
        &pool,
        &agent.id,
        &assistant_text("summary"),
        tail_start,
    )
    .await
    .unwrap();

    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, created_at FROM agent_history WHERE agent_id = ? ORDER BY created_at ASC",
    )
    .bind(&agent.id)
    .fetch_all(&pool)
    .await
    .unwrap();

    assert_eq!(rows.len(), 3, "expected [summary, a1, a2] after compaction");
    let summary_ts = rows[0].1;
    let first_tail_ts = rows[1].1;
    assert!(
        summary_ts < first_tail_ts,
        "summary ts {summary_ts} must sort before first tail ts {first_tail_ts}",
    );
    assert_eq!(
        summary_ts,
        earliest_tail_ts - 1,
        "summary ts must be one less than the preserved earliest tail ts"
    );
}

#[tokio::test]
async fn replace_history_prefix_rejects_non_positive_rowid() {
    // Caller bugs that produce a non-existent rowid would otherwise silently
    // degrade to whole-replace or "do nothing"; surface them.
    let pool = test_pool().await;
    let agent = db::create_agent(
        &pool,
        "rowid-guard",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    db::append_history_message(&pool, &agent.id, &user_msg("x"), None, Some("user"))
        .await
        .unwrap();
    let summary = assistant_text("S");
    let err = db::replace_history_prefix_with_summary(&pool, &agent.id, &summary, 0)
        .await
        .expect_err("zero rowid must be rejected");
    let msg = format!("{err}");
    assert!(
        msg.contains("non-positive"),
        "expected error to name non-positive rowid; got: {msg}"
    );
}
