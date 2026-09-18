//! Tail-preserving compaction.
//!
//! `pick_tail_split` finds a split point with a meaningful pre-tail, walking
//! back over `ChatRole::Tool` rows so the tail never starts orphaned (`None`
//! if nothing's worth summarizing). `replace_history_prefix_with_summary`
//! keeps tail rows verbatim and puts the summary first.

use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};
use saturn::context::{
    format_summary_message, pick_compaction_strategy, pick_tail_split, CompactionStrategy,
};
use saturn::db;

use crate::common::test_pool;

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

/// Produces ~`approx_tokens` of text (cl100k_base ~1 token/word for ASCII).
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
}

#[test]
fn pick_tail_split_returns_none_when_history_fits_in_tail() {
    // Whole history fits in the tail target — nothing to summarize.
    let history = vec![user_msg("tiny"), assistant_text("tiny answer")];
    assert!(pick_tail_split(&history, 100_000).is_none());
}

#[test]
fn pick_tail_split_returns_none_when_pretail_below_floor() {
    // Pre-tail is below the 4K-token MIN_PRETAIL_TOKENS floor.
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
    // Walk-back must pull the split off a Tool response onto the preceding
    // Assistant(tool_calls), so the tail doesn't start orphaned.
    let history = vec![
        user_msg(&padding(5_000)),
        assistant_text(&padding(5_000)),
        user_msg(&padding(5_000)),
        assistant_tool_call("call_1", "bash"),
        tool_response("call_1", "stdout: hi"),
        assistant_text("final answer"),
    ];

    let split = pick_tail_split(&history, 50).expect("should split");
    // Split's first row must not be a Tool response (would split the round).
    assert_ne!(
        history[split].role,
        ChatRole::Tool,
        "tail must not start with a Tool response (orphaned from its ToolCall)"
    );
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

#[test]
fn pick_tail_split_pulls_back_past_interleaved_round() {
    // A row interleaved mid-round (concurrent history writer) sits between
    // the tool_use and its result. The Tool-walkback alone stops at that row,
    // stranding the result in the tail with its tool_use summarized away — a
    // durable orphan the API rejects. The split must land on the owner.
    let history = vec![
        user_msg(&padding(5_000)),
        assistant_text(&padding(5_000)),
        user_msg(&padding(5_000)),
        assistant_tool_call("call_1", "bash"),
        user_msg("[notice] system prompt changed"),
        tool_response("call_1", &padding(100)),
        assistant_text("final answer"),
    ];

    let split = pick_tail_split(&history, 50).expect("should split");
    assert!(
        split <= 3,
        "tail keeps the round's tool_use (idx 3); got split={split}"
    );
}

#[test]
fn pick_tail_split_keeps_tail_rounds_with_repeated_ids() {
    // Moonshot-shaped ids repeat across rounds. A tail response whose true
    // (nearest-preceding) owner is also in the tail must not drag the split
    // back to the FIRST same-id round — that degrades every compaction of
    // such histories to WholeReplace.
    let history = vec![
        user_msg(&padding(5_000)),
        assistant_tool_call("functions.bash:0", "bash"),
        tool_response("functions.bash:0", "round 1 result"),
        user_msg(&padding(5_000)),
        assistant_tool_call("functions.bash:0", "bash"),
        tool_response("functions.bash:0", &padding(100)),
        assistant_text("final answer"),
    ];

    let split = pick_tail_split(&history, 50).expect("should split");
    assert_eq!(
        split, 4,
        "tail starts at the round whose response it holds, not round 1"
    );
}

#[tokio::test]
async fn prefix_compaction_remaps_live_fork_snapshots() {
    // Seqs are AUTOINCREMENT: reinserted tail rows all sit above any
    // pre-compaction bound, so an unremapped fork would inherit an EMPTY
    // view. The remap must keep the fork's logical view: summary + tail
    // rows that were within its old bound.
    let pool = test_pool().await;
    let parent = db::create_agent(
        &pool,
        "remap-parent",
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
    for (label, m) in [
        ("user", user_msg("u1")),
        ("self", assistant_text("a1")),
        ("user", user_msg("u2")),
        ("self", assistant_text("a2")),
        ("self", assistant_text("a3")),
    ] {
        db::append_history_message(&pool, &parent.id, &m, None, Some(label))
            .await
            .unwrap();
    }
    let rowids = db::get_own_history_rowids(&pool, &parent.id).await.unwrap();

    // Fork snapshotted up to a2 (4th row) — sees [u1, a1, u2, a2] inherited.
    let fork = db::create_ephemeral_agent(
        &pool,
        "remap-fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(rowids[3]),
    )
    .await
    .unwrap();

    // Compact keeping [a2, a3] as the tail.
    db::replace_history_prefix_with_summary(
        &pool,
        &parent.id,
        &assistant_text("summary of u1/a1/u2"),
        rowids[3],
    )
    .await
    .unwrap();

    let view = db::get_history_messages(&pool, &fork.id).await.unwrap();
    let texts: Vec<String> = view
        .iter()
        .map(|m| match m.content.parts().first() {
            Some(ContentPart::Text(t)) => t.clone(),
            other => panic!("expected text part, got {other:?}"),
        })
        .collect();
    assert_eq!(
        texts,
        vec!["summary of u1/a1/u2".to_string(), "a2".to_string()],
        "fork must see summary + the tail rows inside its old bound"
    );
}

#[tokio::test]
async fn prefix_compaction_maps_pre_tail_snapshot_to_summary() {
    // Fork bound entirely inside the summarized prefix → its view becomes
    // just the summary, never an empty inherited slice.
    let pool = test_pool().await;
    let parent = db::create_agent(
        &pool,
        "pretail-parent",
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
    for m in [
        user_msg("u1"),
        assistant_text("a1"),
        user_msg("u2"),
        assistant_text("a2"),
    ] {
        db::append_history_message(&pool, &parent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    let rowids = db::get_own_history_rowids(&pool, &parent.id).await.unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        "pretail-fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(rowids[1]),
    )
    .await
    .unwrap();

    db::replace_history_prefix_with_summary(&pool, &parent.id, &assistant_text("S"), rowids[2])
        .await
        .unwrap();

    let view = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(view.len(), 1, "pre-tail bound maps to the summary row");
    assert!(matches!(
        view[0].content.parts().first(),
        Some(ContentPart::Text(t)) if t == "S"
    ));
}

#[tokio::test]
async fn force_truncate_drops_oldest_rows_until_the_history_fits() {
    // The escape hatch behind /retry: summarization already failed, so the
    // only way back is to drop history — visibly, and never all of it.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "trunc", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for i in 0..6 {
        let m = user_msg(&format!("{} row {i}", padding(2_000)));
        db::append_history_message(&pool, &agent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }

    let dropped = saturn::context::force_truncate_to_budget(
        &pool,
        &agent.id,
        5_000,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();
    assert!(dropped > 0, "an over-threshold history must lose rows");

    let after = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert!(
        saturn::context::count_history_tokens(&after) <= 5_000,
        "what remains must fit the threshold"
    );
    let head = format!("{:?}", after[0]);
    assert!(head.contains("TRUNCATED HISTORY"), "loss must be visible");

    // Idempotent: a history already under the threshold is left alone.
    let again = saturn::context::force_truncate_to_budget(
        &pool,
        &agent.id,
        5_000,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();
    assert_eq!(again, 0);
}

#[tokio::test]
async fn force_truncate_pays_for_the_marker_row_it_adds() {
    // Stopping the moment the survivors fit, then inserting the marker, can
    // land the history back over budget — the retried turn compacts again and
    // re-halts, so the operator's escape hatch does nothing.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "marker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let row = padding(1_000);
    let row_cost = saturn::context::count_tokens(&row);
    for _ in 0..6 {
        db::append_history_message(&pool, &agent.id, &user_msg(&row), None, Some("self"))
            .await
            .unwrap();
    }

    // Exactly three rows' worth: the survivors land flush against it.
    let budget = row_cost * 3;
    saturn::context::force_truncate_to_budget(
        &pool,
        &agent.id,
        budget,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();

    let after = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let total = saturn::context::count_history_tokens(&after);
    assert!(total <= budget, "marker pushed {total} over {budget}");
}

#[tokio::test]
async fn force_truncate_announces_the_history_it_invalidated() {
    // Truncation reissues every rowid and seq below the marker; a client that
    // hears nothing keeps rendering rows the DB no longer has.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "announce", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for _ in 0..4 {
        let m = user_msg(&padding(1_000));
        db::append_history_message(&pool, &agent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    let (tx, mut rx) = tokio::sync::broadcast::channel(16);

    saturn::context::force_truncate_to_budget(&pool, &agent.id, 2_000, &tx)
        .await
        .unwrap();

    let mut names = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            saturn::events::SystemEvent::CompactionStarted { .. } => names.push("started"),
            saturn::events::SystemEvent::CompactionCompleted { .. } => names.push("completed"),
            _ => {}
        }
    }
    assert_eq!(names, vec!["started", "completed"], "one terminal event");
}

#[tokio::test]
async fn force_truncate_drops_the_minimum_and_keeps_newer_rows_verbatim() {
    // Dropping more than needed throws away recoverable context; this is the
    // lossiest path in the system and must take the smallest bite that works.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "minimal", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for i in 0..6 {
        let m = user_msg(&format!("{} row{i}", padding(1_000)));
        db::append_history_message(&pool, &agent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }

    // ~6k total; a 4.4k threshold fits only once the two oldest are gone.
    let dropped = saturn::context::force_truncate_to_budget(
        &pool,
        &agent.id,
        4_400,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();
    assert_eq!(dropped, 2, "must take the smallest bite that fits");

    let after = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let text = format!("{after:?}");
    assert!(
        !text.contains("row0") && !text.contains("row1"),
        "oldest go"
    );
    for kept in ["row2", "row3", "row4", "row5"] {
        assert!(text.contains(kept), "{kept} must survive verbatim");
    }
}

#[tokio::test]
async fn force_truncate_refuses_a_fork_with_a_live_inherited_bound() {
    // Inherited rows aren't this agent's to delete; without the guard the
    // rowid index runs past the end and panics inside the retry handler.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "tp", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for i in 0..3 {
        let m = user_msg(&format!("{} p{i}", padding(2_000)));
        db::append_history_message(&pool, &parent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    let rowids = db::get_own_history_rowids(&pool, &parent.id).await.unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        "tf",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(rowids[2]),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &fork.id,
        &user_msg(&padding(2_000)),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let dropped = saturn::context::force_truncate_to_budget(
        &pool,
        &fork.id,
        1_000,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();
    assert_eq!(dropped, 0, "a fork's inherited rows are not ours to drop");
    assert_eq!(
        db::get_own_history_rowids(&pool, &fork.id)
            .await
            .unwrap()
            .len(),
        1,
        "the fork's own history is untouched"
    );
}

#[tokio::test]
async fn force_truncate_converges_on_a_single_oversized_row() {
    // One huge tool result or attachment can exceed the threshold alone.
    // Keeping it would leave the prompt unservable and bounce the operator
    // between halt and retry forever, so it goes too.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "one-row", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &agent.id,
        &user_msg(&padding(20_000)),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let dropped = saturn::context::force_truncate_to_budget(
        &pool,
        &agent.id,
        5_000,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();
    assert_eq!(dropped, 1);

    let after = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(after.len(), 1, "the marker is all that remains");
    assert!(
        saturn::context::count_history_tokens(&after) <= 5_000,
        "retry must leave a servable prompt or it halts again"
    );
}

#[tokio::test]
async fn force_truncate_writes_nothing_when_already_under_threshold() {
    // Reporting 0 must mean nothing was written — a "0 dropped" marker would
    // GROW the history and churn every rowid, the opposite of the job.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "small", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(&pool, &agent.id, &user_msg("tiny"), None, Some("self"))
        .await
        .unwrap();
    let before = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();

    let dropped = saturn::context::force_truncate_to_budget(
        &pool,
        &agent.id,
        5_000,
        &tokio::sync::broadcast::channel(8).0,
    )
    .await
    .unwrap();

    assert_eq!(dropped, 0);
    assert_eq!(
        db::get_own_history_rowids(&pool, &agent.id).await.unwrap(),
        before,
        "reporting 0 must mean nothing was written"
    );
}

#[tokio::test]
async fn whole_replace_drops_the_forks_own_inherited_bound() {
    // The summary covers the inherited rows, so the bound must go — leaving it
    // re-prepends the parent prefix on every load, and a fork whose inherited
    // history alone clears the threshold re-summarizes it every turn forever.
    let pool = test_pool().await;
    let parent = db::create_agent(
        &pool,
        "conv-parent",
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
    for m in [user_msg("p1"), assistant_text("p2"), user_msg("p3")] {
        db::append_history_message(&pool, &parent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    let rowids = db::get_own_history_rowids(&pool, &parent.id).await.unwrap();

    let fork = db::create_ephemeral_agent(
        &pool,
        "conv-fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(rowids[2]),
    )
    .await
    .unwrap();
    db::append_history_message(&pool, &fork.id, &assistant_text("f1"), None, Some("self"))
        .await
        .unwrap();
    assert_eq!(
        db::get_history_messages(&pool, &fork.id)
            .await
            .unwrap()
            .len(),
        4,
        "fork starts with 3 inherited + 1 own"
    );

    let summary = saturn::context::format_summary_message(999, "everything so far");
    db::replace_history_with_summary(&pool, &fork.id, &summary)
        .await
        .unwrap();

    let after = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(after.len(), 1, "compacted fork keeps only its summary");
    // Parent is untouched — the fork only ever owned its own rows.
    assert_eq!(
        db::get_history_messages(&pool, &parent.id)
            .await
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn whole_replace_remaps_fork_snapshots_to_summary() {
    let pool = test_pool().await;
    let parent = db::create_agent(
        &pool,
        "whole-parent",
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
    for m in [user_msg("u1"), assistant_text("a1")] {
        db::append_history_message(&pool, &parent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    let rowids = db::get_own_history_rowids(&pool, &parent.id).await.unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        "whole-fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(rowids[1]),
    )
    .await
    .unwrap();

    db::replace_history_with_summary(&pool, &parent.id, &assistant_text("W"))
        .await
        .unwrap();

    let view = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(view.len(), 1);
    assert!(matches!(
        view[0].content.parts().first(),
        Some(ContentPart::Text(t)) if t == "W"
    ));
}

#[tokio::test]
async fn replace_history_prefix_with_summary_keeps_tail_verbatim() {
    // View becomes [summary, ...tail]; tail rows keep from_label/created_at verbatim.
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

// Strategy/format helpers isolate fork/skip/prefix picks from the LLM call.

#[test]
fn strategy_skip_on_empty_history() {
    assert_eq!(
        pick_compaction_strategy(&[], 30_000, false),
        CompactionStrategy::Skip
    );
}

#[test]
fn strategy_whole_replace_for_fork_even_with_large_history() {
    // Forks whole-replace: split can't cross the inherited/own history boundary.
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
    // tail_tokens=0 must degrade to whole-replace, not silently skip compaction.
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
    // Pre-tail too small → whole-replace, not skip (threshold already tripped).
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
    // Banner names only the summarized prefix's token count, not full history.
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
async fn summary_created_at_sorts_before_tail_timestamps() {
    // Tail rows keep their original timestamps and clients display them; a `now()` summary would render as newer than the tail below it. Invariant: summary's created_at is min(tail.created_at) - 1.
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
    // Bad rowids must error, not silently degrade to whole-replace/no-op.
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

#[tokio::test]
async fn compaction_reissues_seqs_above_the_precompaction_max() {
    // `seq` is never reused, so rows written after/by a compaction carry seqs strictly greater than any already served. Without AUTOINCREMENT, the delete-then-reinsert in both replace paths would reuse freed table-max rowids, colliding with seqs clients dedup on.
    let pool = test_pool().await;
    let agent = db::create_agent(
        &pool,
        "seq-agent",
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
    let max_before_prefix = *rowids.last().unwrap();
    let tail_start = rowids[2];

    // Prefix compaction: summary + re-inserted tail all get fresh seqs.
    db::replace_history_prefix_with_summary(
        &pool,
        &agent.id,
        &assistant_text("summary"),
        tail_start,
    )
    .await
    .unwrap();
    let after_prefix = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    assert_eq!(after_prefix.len(), 3, "expected [summary, u2, a2]");
    assert!(
        after_prefix.iter().all(|r| *r > max_before_prefix),
        "prefix compaction must issue seqs above the pre-compaction max \
         ({max_before_prefix}); got {after_prefix:?}"
    );

    // Whole-history compaction: the single summary row too.
    let max_before_full = *after_prefix.last().unwrap();
    db::replace_history_with_summary(&pool, &agent.id, &assistant_text("full summary"))
        .await
        .unwrap();
    let after_full = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    assert_eq!(after_full.len(), 1);
    assert!(
        after_full[0] > max_before_full,
        "full compaction must issue a seq above the pre-compaction max \
         ({max_before_full}); got {after_full:?}"
    );
}

#[tokio::test]
async fn compaction_commit_rechecks_revision_after_waiting_for_the_writer_lock() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::create_pool(&saturn::config::DatabaseConfig {
        path: dir.path().join("race.db").to_string_lossy().into_owned(),
        max_connections: 4,
        ..Default::default()
    })
    .await
    .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let agent = db::create_agent(
        &pool,
        "commit-window",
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
    for text in ["oldest", "middle", "newest"] {
        db::append_history_message(&pool, &agent.id, &user_msg(text), None, Some("user"))
            .await
            .unwrap();
    }
    let snapshot = db::get_history_snapshot(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();

    let mut writer = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let changed = serde_json::to_string(&user_msg("same-count edit won")).unwrap();
    sqlx::query(
        "UPDATE agent_history SET message_json = ? WHERE agent_id = ? AND rowid = \
         (SELECT MIN(rowid) FROM agent_history WHERE agent_id = ?)",
    )
    .bind(changed)
    .bind(&agent.id)
    .bind(&agent.id)
    .execute(&mut *writer)
    .await
    .unwrap();

    let commit = tokio::spawn({
        let pool = pool.clone();
        let revision = snapshot.revision.clone();
        async move {
            db::commit_history_compaction(
                &pool,
                &revision,
                &assistant_text("stale summary"),
                db::HistoryCompactionMode::WholeReplace,
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !commit.is_finished(),
        "commit must wait behind the active writer"
    );
    sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();

    let error = commit
        .await
        .unwrap()
        .expect_err("fresh validation rejects stale snapshot");
    assert!(matches!(
        error,
        db::HistoryCommitError::Conflict {
            expected_rows: 3,
            actual_rows: 3
        }
    ));
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let rendered = format!("{history:?}");
    assert!(rendered.contains("same-count edit won"), "{rendered}");
    assert!(!rendered.contains("stale summary"), "{rendered}");
}
