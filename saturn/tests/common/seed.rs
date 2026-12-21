//! One-line DB fixtures and reads; each panics with context instead of
//! returning a `Result`.

use genai::chat::{ChatMessage, ChatRole};
use saturn::db::{self, Agent, AppendedHistoryRow, Callback, MessageSender};
use saturn::events::SystemEvent;
use saturn::lifecycle::{self, TerminateOutcome};
use sqlx::SqlitePool;
use tokio::sync::broadcast::{self, error::TryRecvError};

/// Ephemeral fork of `target` with no copied identity; `snapshot` bounds the
/// target history it inherits.
pub async fn fork(pool: &SqlitePool, title: &str, target: &Agent, snapshot: Option<i64>) -> Agent {
    db::create_ephemeral_agent(
        pool, title, None, None, None, None, None, None, &target.id, snapshot,
    )
    .await
    .expect("create fork")
}

/// Pending `Ask`-kind callback; `to: None` is user-facing. For the
/// question-less `Spawn` kind use [`super::create_test_callback`].
pub async fn ask_callback(
    pool: &SqlitePool,
    asker: &MessageSender,
    to: Option<&str>,
    wait_secs: u64,
    question: &str,
) -> Callback {
    let callback = db::NewCallback {
        question: Some(question),
        ..db::NewCallback::new(asker, to, wait_secs)
    };
    db::create_callback(pool, callback)
        .await
        .expect("create callback")
}

/// Appends `text` as `role` under the executor's own label for that role:
/// `user`, `self` (assistant) or `system`.
pub async fn say(
    pool: &SqlitePool,
    agent_id: &str,
    role: ChatRole,
    text: &str,
) -> AppendedHistoryRow {
    let from = match role {
        ChatRole::User => "user",
        ChatRole::Assistant => "self",
        ChatRole::System => "system",
        ChatRole::Tool => panic!("tool rows need an explicit label"),
    };
    let message = ChatMessage {
        role,
        content: text.into(),
        options: None,
    };
    db::append_history_message(pool, agent_id, &message, None, Some(from))
        .await
        .expect("append history")
}

/// Raw `users` row (no name validation), as legacy data or another runtime
/// would leave it.
pub async fn insert_user(pool: &SqlitePool, id: &str, display_name: &str) {
    exec(
        pool,
        "INSERT INTO users (id, display_name, created_at) VALUES (?, ?, 0)",
        &[id, display_name],
    )
    .await;
}

/// Terminates `agent_id` with workspace isolation off and no live turns.
pub async fn terminate(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    reason: &str,
) -> TerminateOutcome {
    let workspace = Default::default();
    lifecycle::terminate(
        pool,
        events,
        &workspace,
        &Default::default(),
        agent_id,
        reason,
    )
    .await
    .expect("terminate")
}

pub async fn agent_row(pool: &SqlitePool, id: &str) -> Agent {
    db::get_agent(pool, id)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no agent {id}"))
}

pub async fn callback_row(pool: &SqlitePool, id: &str) -> Callback {
    db::get_callback(pool, id)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no callback {id}"))
}

/// Stored `agent_history` rows of `agent_id` (inherited fork rows excluded).
pub async fn history_len(pool: &SqlitePool, agent_id: &str) -> i64 {
    scalar(
        pool,
        "SELECT COUNT(*) FROM agent_history WHERE agent_id = ?",
        &[agent_id],
    )
    .await
}

/// First column of the one row `sql` returns. `binds` are text; SQLite column
/// affinity converts them for numeric columns.
pub async fn scalar<T>(pool: &SqlitePool, sql: &str, binds: &[&str]) -> T
where
    T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
{
    let mut query = sqlx::query_scalar(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// Runs one statement with text `binds`; returns the rows affected.
pub async fn exec(pool: &SqlitePool, sql: &str, binds: &[&str]) -> u64 {
    let mut query = sqlx::query(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows_affected()
}

/// Every event already queued on `rx`, without waiting; panics if `rx`
/// lagged, since the events it dropped can no longer be asserted on.
pub fn drain<T: Clone>(rx: &mut broadcast::Receiver<T>) -> Vec<T> {
    let mut events = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => events.push(event),
            Err(TryRecvError::Lagged(n)) => panic!("drain: receiver lagged by {n} events"),
            Err(TryRecvError::Empty | TryRecvError::Closed) => return events,
        }
    }
}
