//! Fixtures shared by the agent-cap, continue and duplicate tests.

use genai::chat::{ChatMessage, ChatRole};
use saturn::db::{self, Agent, HistoryOrder};
use sqlx::SqlitePool;

use crate::common::{create_test_agent, say};

/// Appends `text` under an explicit `from` label, optionally message-linked.
pub async fn say_as(
    pool: &SqlitePool,
    agent_id: &str,
    role: ChatRole,
    text: &str,
    from: &str,
    message_id: Option<&str>,
) {
    let message = ChatMessage {
        role,
        content: text.into(),
        options: None,
    };
    db::append_history_message(pool, agent_id, &message, message_id, Some(from))
        .await
        .unwrap();
}

/// A user turn as a logged-in canvas user writes it.
pub async fn tester_says(pool: &SqlitePool, agent_id: &str, text: &str) {
    say_as(pool, agent_id, ChatRole::User, text, "user:u1:tester", None).await;
}

/// `Cartographer` (role `mapper`) with one settled exchange.
pub async fn seed_source(pool: &SqlitePool) -> Agent {
    let source = create_test_agent(pool, "Cartographer", Some("mapper")).await;
    tester_says(pool, &source.id, "remember: the sky is blue").await;
    say(pool, &source.id, ChatRole::Assistant, "noted").await;
    source
}

/// Fork copying `source`'s identity, bounded at its latest history row.
pub async fn identity_fork(pool: &SqlitePool, source: &Agent) -> Agent {
    let snapshot = db::get_latest_history_rowid(pool, &source.id)
        .await
        .unwrap();
    db::create_ephemeral_agent(
        pool,
        &source.title,
        source.role.as_deref(),
        source.parent_id.as_deref(),
        source.system_prompt.as_deref(),
        source.model.as_deref(),
        source.reasoning_effort.as_deref(),
        source.workstream.as_deref(),
        &source.id,
        snapshot,
    )
    .await
    .unwrap()
}

/// An agent's history as `"<from>|<json>"` lines, oldest first.
pub async fn history_blob(pool: &SqlitePool, agent_id: &str) -> String {
    let entries = db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    entries
        .iter()
        .map(|e| {
            let from = e.get("from").and_then(|f| f.as_str()).unwrap_or("");
            format!("{from}|{e}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
