use crate::context;
use crate::db::{self, Agent, Message};
use crate::util::truncate;
use genai::chat::{ChatMessage, ContentPart};
use std::sync::Arc;
use tracing::{info, warn};

use super::message_builder::build_user_content;
use super::{ExecutorContext, ExecutorError};

/// One delivered message: LLM content parts + history `from_label`. Each
/// batched message becomes its own user turn in the same prompt.
pub(super) struct BatchItem {
    pub message: Message,
    pub user_parts: Vec<ContentPart>,
    pub from_label: String,
}

/// `Some(MissingProviderKey)` when the model cannot be keyed: an empty BYOK
/// slot, or a custom provider whose row is gone (denied the adapter's key).
/// `None` for env/API-key-routed or non-BYOK adapters.
pub fn check_provider_key_required(
    model: &str,
    provider_keys: &Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    models_overrides: &crate::config::ModelOverridesMap,
) -> Option<ExecutorError> {
    use genai::adapter::AdapterKind;
    if models_overrides
        .get(model)
        .is_some_and(|entry| entry.retired)
    {
        return Some(ExecutorError::RetiredProvider);
    }
    let adapter = AdapterKind::from_model(model).ok()?;
    let provider = crate::config::resolve_missing_byok_provider(
        models_overrides,
        provider_keys,
        model,
        adapter,
    )?;
    Some(ExecutorError::MissingProviderKey {
        adapter: provider.as_str().to_string(),
    })
}

impl ExecutorContext {
    /// Pre-LLM BYOK gate; the caller halts the agent on `Some`.
    pub(super) fn check_provider_key_or_error(&self, agent: &Agent) -> Option<ExecutorError> {
        let result = check_provider_key_required(
            self.model.as_str(),
            &self.provider_keys,
            &self.overrides(),
        );
        if matches!(result, Some(ExecutorError::MissingProviderKey { .. })) {
            warn!(
                agent_id = %agent.id,
                model = %self.model,
                "Pre-LLM gate: no BYOK key set for adapter — halting agent"
            );
        }
        result
    }

    /// One [`BatchItem`] per message of the next batch, FIFO; `NoMessage`
    /// when there is none or it holds a callback reminder.
    pub(super) async fn fetch_message_and_setup(
        &self,
        agent: &Agent,
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    ) -> Result<Vec<BatchItem>, ExecutorError> {
        let messages = self
            .retry_read(&agent.id, retry, interrupt_rx, || {
                db::get_next_message_batch(&self.pool, &agent.id, agent.workstream.as_deref())
            })
            .await?;
        // A control sentinel, not a failed read: no retry budget or notices.
        if messages.is_empty() || messages.iter().any(db::is_callback_reminder) {
            return Err(ExecutorError::NoMessage);
        }
        self.retry_read(&agent.id, retry, interrupt_rx, || {
            self.setup_messages(agent, messages.clone())
        })
        .await
    }

    pub(super) async fn setup_messages(
        &self,
        agent: &Agent,
        messages: Vec<Message>,
    ) -> Result<Vec<BatchItem>, ExecutorError> {
        let mut items = Vec::with_capacity(messages.len());
        let window = self.context_config.max_tokens;
        for message in messages {
            let (sender_title, from_label) =
                resolve_sender_labels(&self.pool, &message.sender).await?;
            info!(
                agent_id = %agent.id,
                message_id = %message.id,
                from = %sender_title,
                msg_type = ?message.msg_type,
                payload_preview = %truncate(&message.payload, 200),
                "Processing message"
            );
            // Only a fork's own spawn ask is answered by its output.
            let spawn_ask = agent
                .ephemeral_parent_id
                .as_ref()
                .and(agent.spawn_callback_id.as_deref());
            let mut bounded = message.clone();
            bounded.payload =
                context::ingress::bound_text(&message.payload, window, Some(self.archive()))?;
            let user_parts = build_user_content(
                &bounded,
                &sender_title,
                spawn_ask,
                &self.uploads_dir,
                &self.protected_paths,
            )?;
            items.push(BatchItem {
                message,
                user_parts,
                from_label,
            });
        }

        Ok(items)
    }

    /// The compacted history past the threshold, else `history` unchanged.
    pub async fn pre_turn_compaction(
        &self,
        agent_id: &str,
        history: Vec<ChatMessage>,
        token_count: usize,
        interrupt_rx: Option<
            &mut tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        >,
    ) -> Result<Vec<ChatMessage>, ExecutorError> {
        self.pre_turn_compaction_with_retry(
            agent_id,
            token_count,
            interrupt_rx,
            &mut super::llm_retry::RetryState::default(),
        )
        .await
        .map(|compacted| compacted.unwrap_or(history))
    }

    /// `None` when under threshold: the caller keeps its history.
    pub(super) async fn pre_turn_compaction_with_retry(
        &self,
        agent_id: &str,
        token_count: usize,
        interrupt_rx: Option<
            &mut tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        >,
        retry: &mut super::llm_retry::RetryState,
    ) -> Result<Option<Vec<ChatMessage>>, ExecutorError> {
        if token_count < self.compaction_trigger(self.input_budget()) {
            return Ok(None);
        }

        info!(agent_id = %agent_id, tokens = token_count, "History exceeds threshold, compacting");
        match self
            .compact_with_retry(agent_id, token_count, interrupt_rx, retry)
            .await
        {
            Ok((compacted, _)) => {
                info!(agent_id = %agent_id, "Compaction successful");
                Ok(Some(compacted))
            }
            Err(context::CompactionError::Interrupted { cause }) => {
                Err(ExecutorError::InterruptedDuringCompaction { cause })
            }
            // A failed commit can be uncertain: never replay it or continue.
            Err(error) => Err(ExecutorError::Compaction(error)),
        }
    }
}

/// `(sender_title, from_label)`: the LLM "From:" line and the history label
/// (`system`/`user:<id>:<name>`/`<agent_id>:<title>`); deleted is `unknown`.
async fn resolve_sender_labels(
    pool: &sqlx::SqlitePool,
    sender: &db::MessageSender,
) -> Result<(String, String), ExecutorError> {
    let labels = match sender {
        db::MessageSender::System => ("SYSTEM".to_string(), "system".to_string()),
        db::MessageSender::User(user_id) => match db::get_user(pool, user_id).await? {
            Some(u) => (
                u.display_name.clone(),
                format!("user:{}:{}", user_id, u.display_name),
            ),
            None => (
                "unknown user".to_string(),
                format!("user:{}:unknown", user_id),
            ),
        },
        db::MessageSender::Agent(agent_id) => match db::get_agent(pool, agent_id).await? {
            Some(a) => {
                let label = format!("{}:{}", agent_id, a.title);
                (a.title, label)
            }
            None => ("unknown".to_string(), format!("{}:unknown", agent_id)),
        },
    };
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MessageSender;

    #[tokio::test]
    async fn sender_labels_per_sender_and_for_deleted_senders() {
        let pool = crate::test_support::pool().await;
        let user = db::create_user(&pool, "Ada").await.unwrap();
        let agent = crate::test_support::agent(&pool, "Helper").await;
        for (sender, title, label) in [
            (
                MessageSender::User(user.id.clone()),
                "Ada",
                format!("user:{}:Ada", user.id),
            ),
            (
                MessageSender::Agent(agent.id.clone()),
                "Helper",
                format!("{}:Helper", agent.id),
            ),
            (MessageSender::System, "SYSTEM", "system".into()),
            (
                MessageSender::User("gone".into()),
                "unknown user",
                "user:gone:unknown".into(),
            ),
        ] {
            let labels = resolve_sender_labels(&pool, &sender).await.unwrap();
            assert_eq!(labels, (title.to_string(), label), "{sender:?}");
        }
    }

    #[tokio::test]
    async fn a_message_is_bounded_by_the_window_and_not_by_the_ratio() {
        let pool = crate::test_support::pool().await;
        let dir = tempfile::tempdir().unwrap();
        let agent = crate::test_support::agent(&pool, "Reader").await;
        let mut executor = ExecutorContext::for_tests(pool.clone(), Default::default());
        executor.context_config.max_tokens = 100_000;
        executor.token_ratio = context::calibration::TokenRatio::new(3.0);
        executor.workspace_dir = Some(dir.path().into());
        for (bytes, whole) in [(24_000, true), (1_000_000, false)] {
            let (sender, payload) = (MessageSender::System, "x".repeat(bytes));
            let message = db::NewMessage::new(&sender, &agent.id, &payload);
            let message = db::create_message(&pool, message).await.unwrap();
            let batch = executor.setup_messages(&agent, vec![message]).await;
            let [ContentPart::Text(text)] = &batch.unwrap()[0].user_parts[..] else {
                panic!("one text part");
            };
            assert_eq!(text.contains(&payload), whole, "{bytes}");
            assert!(text.len() < 25_000, "{}", text.len());
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "setup/managed_probe.rs"]
pub(crate) mod managed_probe;
