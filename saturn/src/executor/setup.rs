use crate::context;
use crate::db::{self, Agent, Message};
use crate::events::{self, SystemEvent};
use crate::util::truncate;
use genai::chat::{ChatMessage, ContentPart};
use std::sync::Arc;
use tracing::{info, warn};

use super::message_builder::build_user_content;
use super::{ExecutorContext, ExecutorError};

/// One delivered message in a turn's batch: the message itself, its prepared LLM
/// content parts, and the history `from_label` for its user entry. Batched
/// messages each become their own distinct user turn in the same prompt.
pub(super) struct BatchItem {
    pub message: Message,
    pub user_parts: Vec<ContentPart>,
    pub from_label: String,
}

/// Pure check used by the pre-LLM BYOK gate. Extracted from `ExecutorContext`
/// so unit tests can lock the contract without constructing the full context
/// (which carries a SQLite pool, a genai `Client`, a sandbox policy, …).
///
/// Returns `Some(MissingProviderKey)` when the dispatch routes through a
/// BYOK slot (per `resolve_required_byok_provider`) and that slot is empty.
///
/// Returns `None` (= dispatch proceeds) when:
///   - the slot is set, OR
///   - the alias is `api_key_env`-routed (resolver's first branch wins;
///     genai surfaces unset-env as `NoAuthData` through the Llm path), OR
///   - the adapter isn't BYOK-mapped (Ollama, Together, Fireworks, Vertex,
///     etc.) — those reach genai with whatever the resolver set. For non-
///     BYOK adapters this is either ADC (Vertex), no-auth (Ollama), or an
///     env read (`default_auth()` on Together/Fireworks/etc.).
pub fn check_provider_key_required(
    model: &str,
    provider_keys: &Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    models_overrides: &crate::config::ModelOverridesMap,
) -> Option<ExecutorError> {
    use genai::adapter::AdapterKind;
    let adapter = AdapterKind::from_model(model).ok()?;
    // A DB-backed custom-provider model carries its own decrypted key
    // (`resolved_key`); a custom `api_key_env` reads from the process env.
    // Either way the dispatch does NOT route through a BYOK slot, so the gate
    // must not halt on an empty slot. Mirrors the first two branches of
    // `resolve_byok_auth` — without `resolved_key` here the gate false-halts
    // custom-provider models (OpenCode Zen/Go, etc.) whose adapter maps to
    // OpenAI but whose auth is the carried key, with "no provider key set for
    // 'openai'".
    if matches!(
        models_overrides.get(model),
        Some(ovr) if ovr.resolved_key.is_some() || ovr.api_key_env.is_some()
    ) {
        return None;
    }
    let provider = crate::config::resolve_required_byok_provider(models_overrides, model, adapter)?;
    let has_key = match provider_keys.read() {
        Ok(guard) => guard.get(provider).is_some(),
        Err(poisoned) => poisoned.into_inner().get(provider).is_some(),
    };
    if has_key {
        None
    } else {
        Some(ExecutorError::MissingProviderKey {
            adapter: provider.as_str().to_string(),
        })
    }
}

impl ExecutorContext {
    /// Pre-LLM BYOK gate. Returns `Some(MissingProviderKey)` if the model's
    /// resolved adapter has no captured key in the in-memory `ProviderKeys`
    /// store; `None` if the key is set (or the adapter is one we don't
    /// BYOK-route, like Ollama — auth doesn't apply). Pure check, no DB
    /// writes; the dispatcher's existing `Llm` error handler does the
    /// halt-and-emit work after this returns.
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

    /// Step 1: Fetch the next message (and any same-class siblings) and prepare
    /// the user content parts for each.
    ///
    /// Returns one [`BatchItem`] per delivered message, in FIFO order. The first
    /// is the priority-ordered head; the rest are the other pending messages of
    /// the same user-origin dispatch class (Standard / Priority) — see
    /// [`db::get_next_message_batch`]. Non-batchable classes yield a single item.
    /// Errors with [`ExecutorError::NoMessage`] when the inbox has nothing ready.
    pub(super) async fn fetch_message_and_setup(
        &self,
        agent: &Agent,
    ) -> Result<Vec<BatchItem>, ExecutorError> {
        let messages =
            db::get_next_message_batch(&self.pool, &agent.id, agent.workstream.as_deref()).await?;
        if messages.is_empty() {
            return Err(ExecutorError::NoMessage);
        }

        let mut items = Vec::with_capacity(messages.len());
        for message in messages {
            // Compute sender_title (for LLM "From:" line) and from_label (for
            // history storage) per message, so each batched user turn keeps its
            // own attribution even when several senders land in one turn.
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
            let user_parts = build_user_content(&message, &sender_title);
            items.push(BatchItem {
                message,
                user_parts,
                from_label,
            });
        }

        Ok(items)
    }

    /// Step 2: Compact history if it exceeds the token threshold.
    /// Takes ownership of the pre-loaded history and returns either the
    /// compacted summary (when threshold tripped and compaction succeeded)
    /// or the original history unchanged (under threshold OR compaction
    /// failed — caller keeps making progress with what we have).
    pub(super) async fn pre_turn_compaction(
        &self,
        agent_id: &str,
        history: Vec<ChatMessage>,
        token_count: usize,
    ) -> Result<Vec<ChatMessage>, ExecutorError> {
        if token_count < self.context_config.compact_threshold {
            return Ok(history);
        }

        info!(agent_id = %agent_id, tokens = token_count, "History exceeds threshold, compacting");
        events::emit(
            &self.events,
            SystemEvent::CompactionStarted {
                agent_id: agent_id.to_string(),
                token_count,
            },
        );
        match context::compact_history(
            &self.pool,
            agent_id,
            self.model.as_str(),
            &self.client,
            &self.events,
            self.context_config.compact_tail_tokens,
            Some((&history, token_count)),
        )
        .await
        {
            Ok(compacted) => {
                info!(agent_id = %agent_id, "Compaction successful");
                // The prompt prefix is busting anyway — refresh the frozen
                // SKILLS section for free on this turn.
                crate::skills::prompt_cache::invalidate(&self.skills_prompt_cache, agent_id);
                Ok(compacted)
            }
            Err(e) => {
                warn!(agent_id = %agent_id, error = %e, "Compaction failed, continuing anyway");
                Ok(history)
            }
        }
    }
}

/// Resolve a message sender to `(sender_title, from_label)`.
///
/// `sender_title` is the human name shown on the LLM "From:" line; `from_label`
/// is the persisted history attribution: `"system"`, `"user:<id>:<name>"`, or
/// `"<agent_id>:<title>"`. A deleted user/agent degrades to an `unknown`
/// variant rather than failing the turn.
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
}
