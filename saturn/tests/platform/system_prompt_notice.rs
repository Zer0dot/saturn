//! A system-prompt change appends a passive `system` history notice — no
//! inbox message, no triggered turn.
//!
//! Contract: `PUT /settings/system-prompt` (changed value) notices every
//! non-terminated agent; no-op PUT notices nobody. `PUT /agents/{id}` with a
//! changed `system_prompt` notices only that agent; else nothing.

use crate::common::{
    create_test_agent, exec, say, test_app_authed, test_app_with_events, Api, Tap,
};
use crate::support::set_executing;
use genai::chat::ChatRole;
use saturn::db::{self, HistoryOrder, MessageType};
use serde_json::{json, Value};
use sqlx::SqlitePool;

const SYSTEM_PROMPT_URI: &str = "/api/v1/settings/system-prompt";

/// Sysprompt notice fragment — distinct from the rename notice (also `system`).
const SYSPROMPT: &str = "Your instructions were updated";

async fn set_global(api: &Api, value: &str) {
    api.put(SYSTEM_PROMPT_URI, json!({ "value": value }))
        .await
        .ok();
}

async fn put_agent(api: &Api, id: &str, body: Value) {
    api.put(&format!("/api/v1/agents/{id}"), body).await.ok();
}

/// Passive `from_label='system'` rows in an agent's history whose JSON
/// contains `fragment` (`""` counts every one).
async fn notices(pool: &SqlitePool, agent_id: &str, fragment: &str) -> usize {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.get("from").and_then(|f| f.as_str()) == Some("system"))
        .filter(|e| e.to_string().contains(fragment))
        .count()
}

async fn mark_fork(pool: &SqlitePool, parent_id: &str, fork_id: &str) {
    let sql = "UPDATE agents SET ephemeral_parent_id = ? WHERE id = ?";
    exec(pool, sql, &[parent_id, fork_id]).await;
}

/// Notice must never make the agent dispatch-ready (no inbox row → no turn).
async fn assert_not_dispatch_ready(pool: &SqlitePool, agent_id: &str) {
    let inbox = db::get_agent_inbox(pool, agent_id, false).await.unwrap();
    assert!(
        inbox.iter().all(|m| m.msg_type != MessageType::System),
        "notice must not create an inbox System message"
    );
    assert!(
        db::get_next_message(pool, agent_id, None)
            .await
            .unwrap()
            .is_none(),
        "notice must not make the agent dispatch-ready"
    );
}

#[tokio::test]
async fn changed_global_addendum_notifies_active_agents() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let a = create_test_agent(&pool, "alpha", None).await;
    let b = create_test_agent(&pool, "beta", None).await;

    set_global(&api, "Always be terse.").await;

    for agent in [&a, &b] {
        assert_eq!(notices(&pool, &agent.id, "").await, 1, "{}", agent.title);
        assert_not_dispatch_ready(&pool, &agent.id).await;
    }
}

#[tokio::test]
async fn unchanged_global_addendum_notifies_nobody() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let a = create_test_agent(&pool, "alpha", None).await;

    for save in 1..=2 {
        set_global(&api, "Always be terse.").await;
        assert_eq!(notices(&pool, &a.id, "").await, 1, "save {save}");
    }
}

#[tokio::test]
async fn changed_global_addendum_skips_terminated_agents_and_forks() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let live = create_test_agent(&pool, "live", None).await;
    let dead = create_test_agent(&pool, "dead", None).await;
    let fork = create_test_agent(&pool, "fork", None).await;
    db::transition_agent_status(
        &pool,
        &dead.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .unwrap();
    mark_fork(&pool, &live.id, &fork.id).await;

    set_global(&api, "New global rule.").await;

    assert_eq!(notices(&pool, &live.id, "").await, 1);
    assert_eq!(notices(&pool, &dead.id, "").await, 0, "terminated");
    assert_eq!(
        notices(&pool, &fork.id, "").await,
        0,
        "ephemeral forks must not receive the system-prompt-changed notice"
    );
}

/// Each notice emits display-only `agent.history_updated`, never
/// `message.sent` (reserved for inbox messages — would look like a pending
/// turn), and its `seq`/`created_at` are the persisted row's, not re-stamped
/// emit-time values that could break client dedup.
#[tokio::test]
async fn notices_emit_history_updated_sse_with_row_identity() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "sse-tester").await;

    for (index, (global, body)) in [
        (true, json!({ "value": "Always be terse." })),
        (false, json!({ "title": "renamed" })),
        (
            false,
            json!({ "system_prompt": "You speak only in haiku." }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let agent = create_test_agent(&pool, &format!("agent-{index}"), None).await;
        let mut tap = Tap::new(&events_tx, &[&agent.id]);
        let uri = if global {
            SYSTEM_PROMPT_URI.to_string()
        } else {
            format!("/api/v1/agents/{}", agent.id)
        };
        api.put(&uri, body.clone()).await.ok();

        let (seq, created_at): (i64, i64) = sqlx::query_as(
            "SELECT rowid, created_at FROM agent_history WHERE agent_id = ? \
             ORDER BY rowid DESC LIMIT 1",
        )
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        for entry in history_entries(&mut tap, &agent.id, &body) {
            assert_eq!(entry["from"], "system", "{body}");
            assert_eq!(
                entry["seq"].as_i64(),
                Some(seq),
                "SSE seq must be the persisted rowid: {body}"
            );
            assert_eq!(
                entry["created_at"].as_i64(),
                Some(created_at),
                "SSE created_at must equal the persisted row's timestamp: {body}"
            );
        }
    }
}

/// Every `agent.history_updated` entry queued for `agent_id` (at least one);
/// panics on a `message.sent` to it.
fn history_entries(tap: &mut Tap, agent_id: &str, why: &Value) -> Vec<Value> {
    let mut entries = Vec::new();
    for mut event in tap.drain() {
        match event["type"].as_str().unwrap() {
            "agent_history_updated" => {
                assert_eq!(event["agent_id"], agent_id, "{why}");
                entries.push(event["entry"].take());
            }
            "message_sent" => panic!("notice must not emit message.sent: {why}"),
            _ => {}
        }
    }
    assert!(
        !entries.is_empty(),
        "expected an agent.history_updated SSE event: {why}"
    );
    entries
}

#[tokio::test]
async fn changed_per_agent_prompt_notifies_only_that_agent() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let target = create_test_agent(&pool, "target", None).await;
    let other = create_test_agent(&pool, "other", None).await;

    let body = json!({ "system_prompt": "You speak only in haiku." });
    put_agent(&api, &target.id, body).await;

    assert_eq!(notices(&pool, &target.id, "").await, 1);
    assert_eq!(notices(&pool, &other.id, "").await, 0);
    assert_not_dispatch_ready(&pool, &target.id).await;
}

#[tokio::test]
async fn per_agent_put_without_a_prompt_change_notifies_nobody() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let prompted = db::create_agent(
        &pool,
        db::NewAgent {
            system_prompt: Some("Speak in haiku."),
            ..db::NewAgent::new("prompted")
        },
    )
    .await
    .unwrap();
    let unset = create_test_agent(&pool, "unset", None).await;
    assert!(unset.system_prompt.is_none());
    let parent = create_test_agent(&pool, "parent", None).await;
    let fork = create_test_agent(&pool, "fork", None).await;
    mark_fork(&pool, &parent.id, &fork.id).await;

    for (agent, body, why) in [
        (
            &prompted,
            json!({ "system_prompt": "Speak in haiku." }),
            "unchanged prompt",
        ),
        (
            &unset,
            json!({ "system_prompt": "" }),
            "None -> \"\" is a no-op",
        ),
        (
            &fork,
            json!({ "system_prompt": "Fork-specific instructions." }),
            "fork",
        ),
    ] {
        put_agent(&api, &agent.id, body).await;
        assert_eq!(notices(&pool, &agent.id, "").await, 0, "{why}");
    }
}

#[tokio::test]
async fn a_new_role_is_told_once_and_is_no_prompt_change() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    let a = create_test_agent(&pool, "alpha", None).await;
    let long = "sing ".repeat(2_000);
    for (role, told, total) in [
        ("", "role", 0),
        ("poet", "changed to: poet", 1),
        ("poet", "changed to: poet", 1),
        ("", "role has been removed", 2),
        // The escapes of the notice, themselves in JSON.
        ("Poet.\nRhyme.\u{200b}", r"to: Poet.\\nRhyme.\\u200b", 3),
        (&long, "sing … (2000 more characters)", 4),
    ] {
        put_agent(&api, &a.id, json!({ "role": role })).await;
        assert_eq!(notices(&pool, &a.id, "").await, total, "{role:?}");
        assert_eq!(notices(&pool, &a.id, told).await, total.min(1), "{role:?}");
    }
    assert_eq!(notices(&pool, &a.id, SYSPROMPT).await, 0);
    assert_not_dispatch_ready(&pool, &a.id).await;
}

/// During a turn only its owner may append: edits wait, and dedup there too.
#[tokio::test]
async fn notices_wait_for_the_running_turn_and_dedup_in_the_queue() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "editor").await;
    let a = create_test_agent(&pool, "alpha", None).await;
    set_executing(&pool, &a.id).await;
    let mut tap = Tap::new(&events, &[&a.id]);

    set_global(&api, "First rule.").await;
    set_global(&api, "Second rule.").await;
    put_agent(&api, &a.id, json!({ "title": "beta" })).await;
    set_global(&api, "Third rule.").await;
    assert_eq!(notices(&pool, &a.id, "").await, 0);
    assert!(tap.drain_history().is_empty());

    let stored = db::append_queued_notices(&pool, &a.id).await.unwrap();
    let texts = stored.iter().map(|(row, _)| row.content.first_text());
    let told = texts.map(|text| text.unwrap().contains(SYSPROMPT));
    assert_eq!(told.collect::<Vec<_>>(), [true, false, true]);
}

/// A change dedups only against an immediately preceding sysprompt notice: a
/// turn or a rename notice on top lets the next change append again, and
/// clearing to `""` still counts as a change.
#[tokio::test]
async fn sysprompt_notice_dedups_only_against_the_latest_row() {
    enum Between {
        Nothing,
        Turn,
        Rename,
    }
    for (second, between, expected, why) in [
        (
            "Second rule.",
            Between::Nothing,
            1,
            "back-to-back changes dedup to one notice",
        ),
        (
            "Second rule.",
            Between::Turn,
            2,
            "a change after a turn appends again",
        ),
        ("", Between::Turn, 2, "clearing after a turn appends again"),
        (
            "Second rule.",
            Between::Rename,
            2,
            "a rename notice on top is no dedup",
        ),
    ] {
        let (app, pool, cookie) = test_app_authed().await;
        let api = Api::new(&app, &cookie);
        let a = create_test_agent(&pool, "alpha", None).await;

        set_global(&api, "First rule.").await;
        assert_eq!(notices(&pool, &a.id, SYSPROMPT).await, 1, "{why}");
        match between {
            Between::Nothing => {}
            Between::Turn => {
                say(&pool, &a.id, ChatRole::Assistant, "Understood.").await;
            }
            Between::Rename => put_agent(&api, &a.id, json!({ "title": "alpha-renamed" })).await,
        }
        set_global(&api, second).await;
        assert_eq!(notices(&pool, &a.id, SYSPROMPT).await, expected, "{why}");
        let renames = usize::from(matches!(between, Between::Rename));
        assert_eq!(notices(&pool, &a.id, "").await, expected + renames, "{why}");
        assert_not_dispatch_ready(&pool, &a.id).await;
    }
}
