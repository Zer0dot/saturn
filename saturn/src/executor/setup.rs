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

/// Pure BYOK-gate check (no DB/client), for standalone tests.
/// `Some(MissingProviderKey)` when the model cannot be keyed — an empty BYOK
/// slot, or a custom-provider name whose row is gone and which is denied the
/// adapter's key; `None` for env/API-key-routed or non-BYOK adapters.
pub fn check_provider_key_required(
    model: &str,
    provider_keys: &Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    models_overrides: &crate::config::ModelOverridesMap,
) -> Option<ExecutorError> {
    use genai::adapter::AdapterKind;
    if models_overrides
        .get(model)
        .is_some_and(|entry| entry.claude_oauth && (entry.deny || entry.resolved_key.is_none()))
    {
        return Some(ExecutorError::ClaudeSubscriptionUnavailable);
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
    /// Pre-LLM BYOK gate: `Some(MissingProviderKey)` when the model resolves
    /// to no usable key (unless it's not BYOK-routed, e.g. Ollama).
    /// Pure check — the `Llm` error handler does the halt-and-emit after this.
    pub(super) fn check_provider_key_or_error(&self, agent: &Agent) -> Option<ExecutorError> {
        let overrides_guard = self
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let result =
            check_provider_key_required(self.model.as_str(), &self.provider_keys, &overrides_guard);
        drop(overrides_guard);
        if matches!(result, Some(ExecutorError::MissingProviderKey { .. })) {
            warn!(
                agent_id = %agent.id,
                model = %self.model,
                "Pre-LLM gate: no BYOK key set for adapter — halting agent"
            );
        }
        result
    }

    /// Step 1: fetch next message batch + prepare user content. Returns one
    /// [`BatchItem`] per message, FIFO (head=priority; rest=same dispatch
    /// class, see [`db::get_next_message_batch`]). Errors `NoMessage` if empty.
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
        if messages.is_empty() {
            return Err(ExecutorError::NoMessage);
        }

        if messages.iter().any(db::is_callback_reminder) {
            return Err(ExecutorError::NoMessage);
        }
        // NoMessage/reminder ownership above is a control sentinel, not a
        // failed read: it must not consume retry budget or publish notices.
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
        for message in messages {
            // sender_title (LLM "From:") + from_label (history) per message.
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
            bounded.payload = context::ingress::bound_text(
                &message.payload,
                self.input_budget(),
                Some(self.archive()),
            )?;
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

    /// Step 2: compact history past the token threshold. Returns the
    /// compacted summary on success, or the original history under threshold.
    /// Failed safe operations exhaust the turn's shared retry budget.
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
                // Prompt prefix already busting — refresh frozen SKILLS section for free.
                crate::skills::prompt_cache::invalidate(&self.skills_prompt_cache, agent_id);
                Ok(Some(compacted))
            }
            Err(context::CompactionError::Interrupted { cause }) => {
                Err(ExecutorError::InterruptedDuringCompaction { cause })
            }
            // Safe reads and provider calls already exhausted the shared budget.
            // A failed commit can be uncertain: never replay it or continue blindly.
            Err(error) => Err(ExecutorError::Compaction(error)),
        }
    }
}

/// Resolve a sender to `(sender_title, from_label)` — title for the LLM
/// "From:" line, from_label for history (`system`/`user:<id>:<name>`/
/// `<agent_id>:<title>`). Deleted sender degrades to `unknown`, doesn't fail.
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
    use crate::db::{self, MessageSender};

    async fn mem_pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn from_label_is_per_sender() {
        let pool = mem_pool().await;
        let user = db::create_user(&pool, "Ada").await.unwrap();
        let agent = db::create_agent(&pool, "Helper", None, None, None, None, None, None, false)
            .await
            .unwrap();

        let (title, label) = resolve_sender_labels(&pool, &MessageSender::User(user.id.clone()))
            .await
            .unwrap();
        assert_eq!(title, "Ada");
        assert_eq!(label, format!("user:{}:Ada", user.id));

        let (title, label) = resolve_sender_labels(&pool, &MessageSender::Agent(agent.id.clone()))
            .await
            .unwrap();
        assert_eq!(title, "Helper");
        assert_eq!(label, format!("{}:Helper", agent.id));

        let (title, label) = resolve_sender_labels(&pool, &MessageSender::System)
            .await
            .unwrap();
        assert_eq!(title, "SYSTEM");
        assert_eq!(label, "system");
    }

    #[tokio::test]
    async fn from_label_degrades_for_deleted_sender() {
        let pool = mem_pool().await;
        let (title, label) = resolve_sender_labels(&pool, &MessageSender::User("gone".into()))
            .await
            .unwrap();
        assert_eq!(title, "unknown user");
        assert_eq!(label, "user:gone:unknown");
    }

    // Gate must agree with dispatch-time auth resolution: fires only when the
    // resolved BYOK slot is empty, defers to any carried key/api_key_env.
    mod byok_gate {
        use super::*;
        use crate::config::{ModelOverride, ModelOverridesMap};
        use crate::provider_keys::{ProviderKeys, ProviderName};
        use std::sync::RwLock;

        fn keys(with: Option<ProviderName>) -> Arc<RwLock<ProviderKeys>> {
            let mut pk = ProviderKeys::empty();
            if let Some(p) = with {
                pk.set(p, "sk-test".to_string());
            }
            Arc::new(RwLock::new(pk))
        }

        #[test]
        fn mapped_provider_without_key_fires() {
            let err =
                check_provider_key_required("gpt-4o", &keys(None), &ModelOverridesMap::default());
            assert!(matches!(
                err,
                Some(ExecutorError::MissingProviderKey { adapter }) if adapter == "openai"
            ));
        }

        #[test]
        fn mapped_provider_with_key_does_not_fire() {
            let err = check_provider_key_required(
                "gpt-4o",
                &keys(Some(ProviderName::OpenAI)),
                &ModelOverridesMap::default(),
            );
            assert!(err.is_none());
        }

        #[test]
        fn api_key_env_override_does_not_fire() {
            let mut overrides = ModelOverridesMap::default();
            overrides.insert(
                "openai::kimi".to_string(),
                ModelOverride {
                    api_key_env: Some("MOONSHOT_API_KEY".to_string()),
                    ..Default::default()
                },
            );
            let err = check_provider_key_required("openai::kimi", &keys(None), &overrides);
            assert!(err.is_none());
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "setup/managed_probe.rs"]
pub(crate) mod managed_probe;
