//! Durable side conversations. A round's hidden execution, frozen context,
//! callback, inbox message and deduplication key become visible in one commit.
use super::{agents, callbacks, history, messages, new_id, now};
use crate::db::{Agent, Callback, CallbackStatus, Message, MessageSender, MessageType};
use genai::chat::{ChatMessage, ChatRole};
use sqlx::{SqliteConnection, SqlitePool};

#[derive(Debug, thiserror::Error)]
pub enum AskExchangeError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Ask exchange not found")]
    NotAsk,
    #[error("The latest Ask is still pending")]
    Pending,
    #[error("This Ask was already continued in a new agent")]
    Promoted,
    #[error("request_id was already used with a different request")]
    RequestConflict,
    #[error("Could not derive a free name; pass an explicit title")]
    NameCollision,
    #[error("The target is no longer available")]
    TargetUnavailable,
    #[error("Persistent agent cap reached ({current}/{max})")]
    CapReached { current: usize, max: usize },
}

#[derive(Clone, Debug, serde::Serialize, sqlx::FromRow)]
pub struct AskExchangeState {
    pub exchange_id: String,
    pub target_id: String,
    pub latest_fork_id: String,
    pub promoted_agent_id: Option<String>,
}

#[derive(serde::Serialize)]
pub struct AskExchange {
    #[serde(flatten)]
    pub state: AskExchangeState,
    pub root_callback_id: String,
    pub turns: Vec<Callback>,
}

pub struct CreatedAskRound {
    pub fork: Agent,
    pub callback: Callback,
    pub message: Option<Message>,
    pub exchange_id: String,
}

/// A legacy Ask is recognized by the system-authored guidance, not merely
/// by having a callback (skills, schedules and spawns are not side Asks).
pub(super) async fn exchange_on(
    conn: &mut SqliteConnection,
    fork_id: &str,
) -> Result<AskExchangeState, AskExchangeError> {
    let state = sqlx::query_as::<_, AskExchangeState>(
        "SELECT e.exchange_id, e.target_id, e.latest_fork_id, e.promoted_agent_id
         FROM ask_exchanges e JOIN ask_rounds r ON r.exchange_id = e.exchange_id
         WHERE r.fork_id = ?",
    )
    .bind(fork_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(state) = state {
        return Ok(state);
    }
    let fork = agents::get_agent(&mut *conn, fork_id)
        .await?
        .ok_or(AskExchangeError::NotAsk)?;
    let target_id = fork.ephemeral_parent_id.ok_or(AskExchangeError::NotAsk)?;
    let callback_id = fork.spawn_callback_id.ok_or(AskExchangeError::NotAsk)?;
    let callback = callbacks::get_callback(&mut *conn, &callback_id)
        .await?
        .ok_or(AskExchangeError::NotAsk)?;
    if callback.question.is_none()
        || callback.purpose.is_some()
        || matches!(callback.asker, MessageSender::System)
    {
        return Err(AskExchangeError::NotAsk);
    }
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT message_json FROM agent_history WHERE agent_id = ? AND from_label = 'system'",
    )
    .bind(fork_id)
    .fetch_all(&mut *conn)
    .await?;
    let is_ask = rows.iter().any(|(json,)| {
        serde_json::from_str::<ChatMessage>(json).is_ok_and(|message| {
            message.role == ChatRole::System
                && message.content.iter().any(|part| {
                    part.as_text().is_some_and(|text| {
                        text.starts_with(crate::fork_guidance::FORK_GUIDANCE_PREFIXES[0])
                    })
                })
        })
    });
    if !is_ask {
        return Err(AskExchangeError::NotAsk);
    }
    Ok(AskExchangeState {
        exchange_id: callback_id,
        target_id,
        latest_fork_id: fork_id.into(),
        promoted_agent_id: None,
    })
}

pub(super) async fn register_exchange_on(
    conn: &mut SqliteConnection,
    state: &AskExchangeState,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR IGNORE INTO ask_exchanges (exchange_id, target_id, latest_fork_id) VALUES (?, ?, ?)")
        .bind(&state.exchange_id).bind(&state.target_id).bind(&state.latest_fork_id).execute(&mut *conn).await?;
    sqlx::query("INSERT OR IGNORE INTO ask_rounds (fork_id, exchange_id, callback_id, round) VALUES (?, ?, ?, 0)")
        .bind(&state.latest_fork_id).bind(&state.exchange_id).bind(&state.exchange_id).execute(&mut *conn).await?;
    Ok(())
}

pub async fn get_ask_exchange(
    pool: &SqlitePool,
    fork_id: &str,
) -> Result<AskExchange, AskExchangeError> {
    let mut tx = pool.begin().await?;
    let state = exchange_on(&mut tx, fork_id).await?;
    let mut turns: Vec<Callback> = sqlx::query_as(&format!(
        "{} JOIN ask_rounds r ON r.callback_id = c.id WHERE r.exchange_id = ? ORDER BY r.round ASC",
        callbacks::CALLBACK_SELECT_WITH_TARGET,
    ))
    .bind(&state.exchange_id)
    .fetch_all(&mut *tx)
    .await?;
    if turns.is_empty() {
        turns.push(
            callbacks::get_callback(&mut *tx, &state.exchange_id)
                .await?
                .ok_or(AskExchangeError::NotAsk)?,
        );
    }
    tx.commit().await?;
    Ok(AskExchange {
        root_callback_id: state.exchange_id.clone(),
        state,
        turns,
    })
}

/// Metadata for existing Asked-tab discovery without altering callback privacy
/// rules on /callbacks. The Asked tab itself is already canvas-shared.
pub async fn ask_exchange_ids(
    pool: &SqlitePool,
    target_id: &str,
) -> Result<std::collections::HashMap<String, String>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT r.callback_id, r.exchange_id FROM ask_rounds r JOIN ask_exchanges e ON e.exchange_id = r.exchange_id WHERE e.target_id = ?",
    ).bind(target_id).fetch_all(pool).await?;
    Ok(rows.into_iter().collect())
}

pub async fn create_initial_ask(
    pool: &SqlitePool,
    target: &Agent,
    asker: &MessageSender,
    question: &str,
    options: &[String],
    expected_wait: u64,
    active_snapshot: Option<&[ChatMessage]>,
) -> Result<CreatedAskRound, AskExchangeError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let live = agents::get_agent(&mut *tx, &target.id)
        .await?
        .ok_or(AskExchangeError::TargetUnavailable)?;
    if live.status == crate::db::AgentStatus::Terminated || live.ephemeral_parent_id.is_some() {
        return Err(AskExchangeError::TargetUnavailable);
    }
    if let MessageSender::Agent(id) = asker {
        if agents::get_agent(&mut *tx, id)
            .await?
            .is_none_or(|a| a.status == crate::db::AgentStatus::Terminated)
        {
            return Err(AskExchangeError::TargetUnavailable);
        }
    }
    let snapshot = match active_snapshot {
        Some(snapshot) => crate::ask_snapshot::public_history(snapshot),
        None => crate::ask_snapshot::public_history(
            &history::load_history_snapshot_on(&mut tx, &target.id)
                .await?
                .ok_or(AskExchangeError::TargetUnavailable)?
                .messages,
        ),
    };
    let snapshot: Vec<_> = snapshot
        .into_iter()
        .map(|message| (message, None))
        .collect();
    let round = insert_round_on(
        &mut tx,
        target,
        &target.id,
        asker,
        question,
        options,
        expected_wait,
        &snapshot,
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(round)
}

pub async fn create_ask_follow_up(
    pool: &SqlitePool,
    fork_id: &str,
    asker: &MessageSender,
    question: &str,
    options: &[String],
    expected_wait: u64,
    request_id: &str,
    request_body: &str,
) -> Result<CreatedAskRound, AskExchangeError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let state = exchange_on(&mut tx, fork_id).await?;
    // Replay lookup precedes mutable lifecycle guards: a lost accepted response
    // remains recoverable after answer, promotion or another round.
    let replay: Option<(String, String, String)> = sqlx::query_as(
        "SELECT fork_id, callback_id, request_body FROM ask_rounds WHERE exchange_id = ? AND request_id = ?",
    ).bind(&state.exchange_id).bind(request_id).fetch_optional(&mut *tx).await?;
    if let Some((fork, callback, body)) = replay {
        if body != request_body {
            return Err(AskExchangeError::RequestConflict);
        }
        let fork = agents::get_agent(&mut *tx, &fork)
            .await?
            .ok_or(AskExchangeError::NotAsk)?;
        let callback = callbacks::get_callback(&mut *tx, &callback)
            .await?
            .ok_or(AskExchangeError::NotAsk)?;
        tx.commit().await?;
        return Ok(CreatedAskRound {
            fork,
            callback,
            message: None,
            exchange_id: state.exchange_id,
        });
    }
    if state.promoted_agent_id.is_some() {
        return Err(AskExchangeError::Promoted);
    }
    let (latest, callback) = settled_latest_round(&mut tx, &state).await?;
    let rows = history::load_history_snapshot_on(&mut tx, &latest.id)
        .await?
        .ok_or(AskExchangeError::NotAsk)?
        .into_projectable_rows()?;
    let mut snapshot = crate::ask_snapshot::public_history_with_metadata(rows);
    if let Some(failed) = failed_question(&callback) {
        snapshot.push((failed, None));
    }
    register_exchange_on(&mut tx, &state).await?;
    let round = insert_round_on(
        &mut tx,
        &latest,
        &state.target_id,
        asker,
        question,
        options,
        expected_wait,
        &snapshot,
        Some((&state.exchange_id, request_id, request_body)),
    )
    .await?;
    tx.commit().await?;
    Ok(round)
}

/// The exchange's latest fork and its spawn callback, once that has settled.
async fn settled_latest_round(
    conn: &mut SqliteConnection,
    state: &AskExchangeState,
) -> Result<(Agent, Callback), AskExchangeError> {
    let latest = agents::get_agent(&mut *conn, &state.latest_fork_id)
        .await?
        .ok_or(AskExchangeError::NotAsk)?;
    let callback_id = latest
        .spawn_callback_id
        .as_deref()
        .ok_or(AskExchangeError::NotAsk)?;
    let callback = callbacks::get_callback(&mut *conn, callback_id)
        .await?
        .ok_or(AskExchangeError::NotAsk)?;
    if callback.status == CallbackStatus::Pending {
        return Err(AskExchangeError::Pending);
    }
    Ok((latest, callback))
}

// Failure can precede inbox/history assembly; retain its canonical question.
fn failed_question(callback: &Callback) -> Option<ChatMessage> {
    (callback.status == CallbackStatus::Failed).then(|| {
        ChatMessage::user(format!(
            "[Previous side Ask failed. Question: {}\nFailure: {}]",
            callback.question.as_deref().unwrap_or_default(),
            callback.fail_reason.as_deref().unwrap_or("unknown"),
        ))
    })
}

async fn insert_round_on(
    conn: &mut SqliteConnection,
    config: &Agent,
    target_id: &str,
    asker: &MessageSender,
    question: &str,
    options: &[String],
    expected_wait: u64,
    snapshot: &[(ChatMessage, Option<history::SnapshotMetadata>)],
    continuation: Option<(&str, &str, &str)>,
) -> Result<CreatedAskRound, sqlx::Error> {
    let mut fork = agents::create_ephemeral_agent_with_model_tier(
        &mut *conn,
        &config.title,
        config.role.as_deref(),
        config.parent_id.as_deref(),
        config.system_prompt.as_deref(),
        config.model.as_deref(),
        config.model_tier.as_deref(),
        config.reasoning_effort.as_deref(),
        config.workstream.as_deref(),
        target_id,
        None,
    )
    .await?;
    // Frozen owned rows cannot disappear when the receiver compacts or changes.
    for (message, metadata) in snapshot.iter().chain(std::iter::once(&(
        ChatMessage::system(crate::fork_guidance::ASK_FORK_GUIDANCE),
        None,
    ))) {
        let label = match message.role {
            ChatRole::System => "system",
            ChatRole::User => "user",
            _ => "self",
        };
        let mut json = serde_json::to_value(message)
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let (from_label, created_at, origin, message_id) = match metadata {
            Some(metadata) => {
                crate::tools::task_metadata::project(&mut json, &metadata.task_labels);
                (
                    metadata.from_label.as_deref(),
                    metadata.created_at,
                    metadata.origin.as_deref(),
                    metadata.message_id.as_deref(),
                )
            }
            None => (Some(label), now(), Some("runtime"), None),
        };
        sqlx::query("INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at, origin, message_id) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(new_id()).bind(&fork.id).bind(json.to_string())
            .bind(from_label).bind(created_at).bind(origin).bind(message_id)
            .execute(&mut *conn).await?;
    }
    let callback = callbacks::create_callback(
        &mut *conn,
        callbacks::NewCallback {
            question: Some(question),
            options: (!options.is_empty()).then_some(options),
            ..callbacks::NewCallback::new(asker, Some(&fork.id), expected_wait)
        },
    )
    .await?;
    agents::set_agent_spawn_callback_id(&mut *conn, &fork.id, &callback.id).await?;
    fork.spawn_callback_id = Some(callback.id.clone());
    let exchange_id = continuation
        .map(|(id, _, _)| id)
        .unwrap_or(&callback.id)
        .to_string();
    let round: i64 = if let Some((id, _, _)) = continuation {
        sqlx::query_scalar(
            "SELECT COALESCE(MAX(round), -1) + 1 FROM ask_rounds WHERE exchange_id = ?",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?
    } else {
        sqlx::query(
            "INSERT INTO ask_exchanges (exchange_id, target_id, latest_fork_id) VALUES (?, ?, ?)",
        )
        .bind(&exchange_id)
        .bind(target_id)
        .bind(&fork.id)
        .execute(&mut *conn)
        .await?;
        0
    };
    sqlx::query("INSERT INTO ask_rounds (fork_id, exchange_id, callback_id, round, request_id, request_body) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(&fork.id).bind(&exchange_id).bind(&callback.id).bind(round)
        .bind(continuation.map(|(_, request, _)| request)).bind(continuation.map(|(_, _, body)| body)).execute(&mut *conn).await?;
    sqlx::query("UPDATE ask_exchanges SET latest_fork_id = ? WHERE exchange_id = ?")
        .bind(&fork.id)
        .bind(&exchange_id)
        .execute(&mut *conn)
        .await?;
    let message = messages::create_message(
        &mut *conn,
        messages::NewMessage {
            msg_type: MessageType::CallbackRequest,
            workstream: config.workstream.as_deref(),
            callback_id: Some(&callback.id),
            ..messages::NewMessage::new(asker, &fork.id, question)
        },
    )
    .await?;
    Ok(CreatedAskRound {
        fork,
        callback,
        message: Some(message),
        exchange_id,
    })
}

/// The promotion claim and materialization share one writer transaction: two
/// clicks (or a network retry after restart) can create at most one agent.
pub async fn promote_ask_exchange(
    pool: &SqlitePool,
    fork_id: &str,
    title: Option<&str>,
    cap: Option<usize>,
) -> Result<(Agent, bool), AskExchangeError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let state = exchange_on(&mut tx, fork_id).await?;
    if let Some(id) = &state.promoted_agent_id {
        let agent = agents::get_agent(&mut *tx, id)
            .await?
            .ok_or(AskExchangeError::NotAsk)?;
        tx.commit().await?;
        return Ok((agent, false));
    }
    let (latest, callback) = settled_latest_round(&mut tx, &state).await?;
    if let Some(max) = cap {
        let current: i64 = sqlx::query_scalar(agents::COUNT_PERSISTENT_AGENTS)
            .fetch_one(&mut *tx)
            .await?;
        if current as usize >= max {
            return Err(AskExchangeError::CapReached {
                current: current as usize,
                max,
            });
        }
    }
    register_exchange_on(&mut tx, &state).await?;
    let title = match title {
        Some(title) => title.to_owned(),
        None => 'free: {
            for n in 1..=99 {
                let suffix = if n == 1 {
                    " (continued)".to_string()
                } else {
                    format!(" (continued {n})")
                };
                let candidate = agents::suffixed_agent_title(&latest.title, &suffix);
                if agents::validate_agent_title(&candidate).is_ok()
                    && agents::agent_name_available_on(&mut tx, &candidate, None).await?
                {
                    break 'free candidate;
                }
            }
            return Err(AskExchangeError::NameCollision);
        }
    };
    let agent = agents::materialize_fork_on(&mut tx, &latest, &title, true).await?;
    if let Some(failed) = failed_question(&callback) {
        sqlx::query("INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at, origin) VALUES (?, ?, ?, 'user', ?, 'runtime')")
            .bind(new_id()).bind(&agent.id).bind(serde_json::to_string(&failed).expect("serializable message"))
            .bind(now()).execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE ask_exchanges SET promoted_agent_id = ? WHERE exchange_id = ?")
        .bind(&agent.id)
        .bind(&state.exchange_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((agent, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn promotion_reports_a_collision_once_every_derived_title_is_taken() {
        let pool = crate::test_support::pool().await;
        let target = crate::test_support::agent(&pool, "target").await;
        let asker = MessageSender::User("system".into());
        let ask = create_initial_ask(&pool, &target, &asker, "why?", &[], 0, None)
            .await
            .unwrap();
        callbacks::fulfill_callback(&pool, &ask.callback.id)
            .await
            .unwrap();
        for n in 1..=99 {
            let suffix = match n {
                1 => " (continued)".to_string(),
                n => format!(" (continued {n})"),
            };
            let title = agents::suffixed_agent_title(&ask.fork.title, &suffix);
            crate::test_support::agent(&pool, &title).await;
        }
        let promoted = promote_ask_exchange(&pool, &ask.fork.id, None, None).await;
        assert!(matches!(promoted, Err(AskExchangeError::NameCollision)));

        sqlx::query("UPDATE agents SET status = 'terminated' WHERE title LIKE '% (continued 99)'")
            .execute(&pool)
            .await
            .unwrap();
        let (agent, created) = promote_ask_exchange(&pool, &ask.fork.id, None, None)
            .await
            .unwrap();
        assert!(created && agent.title.ends_with(" (continued 99)"));
    }
}
