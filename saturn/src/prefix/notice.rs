//! Runtime notices: how anything that changes after an epoch began is said.
use super::Baked;
use crate::db;
use crate::events::EventBus;
use serde_json::{json, Value};
use sqlx::SqlitePool;

/// What a notice row reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    /// A scout's receipt.
    Scout,
    /// A tool pinned or unpinned.
    Pin,
    /// A skill attached or detached.
    Skill,
    /// Name, role, restore, duplication or promotion.
    Identity,
    Workstream,
    /// The user edited global or per-agent instructions.
    Instructions,
    /// Asks the model to go on after a turn that ended without a reply.
    Continue,
    /// Repository access, as a fact.
    Github,
    /// Mounts, uploads and platform, as a fact.
    Environment,
    /// Background processes and shell handles, as a fact.
    Processes,
    /// Tools attached, removed or changed since the epoch, as a fact.
    Tools,
    /// Shown to the user, never sent to a provider.
    ProviderError,
}

impl NoticeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scout => "scout",
            Self::Pin => "pin",
            Self::Skill => "skill",
            Self::Identity => "identity",
            Self::Workstream => "workstream",
            Self::Instructions => "instructions",
            Self::Continue => "continue",
            Self::Github => "github",
            Self::Environment => "environment",
            Self::Processes => "processes",
            Self::Tools => "tools",
            Self::ProviderError => "provider_error",
        }
    }
}

/// The `notice` tag of a history row.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub kind: NoticeKind,
    /// The fact the row states, for the next comparison; null for an event.
    pub value: Value,
}

impl Notice {
    pub(crate) fn to_json(&self) -> String {
        tag(self.kind.as_str(), &self.value)
    }
}

/// The stored form of a [`Notice`]; `kind` is a [`NoticeKind::as_str`].
pub(crate) fn tag(kind: &str, value: &Value) -> String {
    json!({"kind": kind, "value": value}).to_string()
}

/// Tells the agent about an event: in its history at once while it is idle,
/// at its turn's next append point while it runs.
pub async fn post(
    pool: &SqlitePool,
    events: &EventBus,
    agent_id: &str,
    kind: NoticeKind,
    body: &str,
) -> Result<(), sqlx::Error> {
    for (message, row) in db::post_notice(pool, agent_id, kind, body).await? {
        events.emit_history(agent_id, &message, "system", &row);
    }
    Ok(())
}

/// What the agent was last told about a fact: its newest notice of `kind`,
/// else what the epoch baked in.
pub async fn last_fact(
    pool: &SqlitePool,
    agent_id: &str,
    baked: &Baked,
    kind: NoticeKind,
) -> Result<Value, sqlx::Error> {
    let told = db::latest_notice(pool, agent_id, kind).await?;
    Ok(told.unwrap_or_else(|| baked.get(kind.as_str()).cloned().unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[tokio::test]
    async fn an_idle_agent_sees_an_event_at_once_and_a_running_one_later() {
        let pool = test_support::pool().await;
        let agent = test_support::agent(&pool, "a").await;
        let (events, _rx) = EventBus::channel(8);
        let tap = test_support::tap(&events, &agent.id).await;
        let post = |body| post(&pool, &events, &agent.id, NoticeKind::Identity, body);
        post("[runtime] renamed").await.unwrap();
        let live = test_support::queued(&tap);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["entry"]["from"], "system");
        assert_eq!(live[0]["entry"]["origin"], "runtime");

        use db::AgentStatus::{Executing, Idle};
        let started = db::transition_agent_status(&pool, &agent.id, Idle, Executing).await;
        assert!(started.unwrap());
        post("[runtime] again").await.unwrap();
        assert!(test_support::queued(&tap).is_empty());
        assert_eq!(
            db::get_history_messages(&pool, &agent.id)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_fact_falls_back_to_the_epoch_until_a_notice_restates_it() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let baked: Baked = serde_json::from_value(json!({"tools": ["ping"]})).unwrap();
        let last = |kind| last_fact(&pool, &id, &baked, kind);
        assert_eq!(last(NoticeKind::Tools).await.unwrap(), json!(["ping"]));
        assert_eq!(last(NoticeKind::Github).await.unwrap(), Value::Null);
        let notice = Some(Notice {
            kind: NoticeKind::Tools,
            value: json!([]),
        });
        let meta = db::RowMeta {
            notice,
            ..Default::default()
        };
        let message = genai::chat::ChatMessage::system("[runtime] detached");
        db::append_history_row(&pool, &id, &message, &[], meta)
            .await
            .unwrap();
        assert_eq!(last(NoticeKind::Tools).await.unwrap(), json!([]));
    }
}
