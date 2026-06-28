use crate::db::{self, Agent};
use crate::github_app::GithubAuth;
use genai::chat::ChatMessage;
use tracing::warn;

use super::message_builder::{self, build_system_prompt, split_binary_message};
use super::setup::BatchItem;
use super::utilities::{
    coalesce_consecutive_user_messages, repair_orphaned_tool_calls,
    sanitize_tool_call_ids_for_provider,
};
use super::{ExecutorContext, ExecutorError};

impl ExecutorContext {
    /// Step 3: Assemble the full message history for the LLM call.
    /// Includes system prompt, history (reloaded if compacted), orphan repair,
    /// and saving the current user message(s).
    ///
    /// Every message in `batch` is appended as its own distinct user turn — both
    /// to persisted history (one `agent_history` row per message, FIFO) and to
    /// the outgoing LLM messages — so a batched turn reads as several consecutive
    /// user messages rather than one merged blob.
    pub(super) async fn build_message_history(
        &self,
        agent: &Agent,
        batch: &[BatchItem],
        history: Vec<ChatMessage>,
        github: Option<&GithubAuth>,
    ) -> Result<Vec<ChatMessage>, ExecutorError> {
        let mut system_prompt = build_system_prompt(
            agent,
            self.workspace_dir.as_deref(),
            self.shared_dir.as_deref(),
            github,
            &self.uploads_dir,
        );
        if let Ok(Some(addendum)) = db::get_setting(&self.pool, "system_prompt_addendum").await {
            if !addendum.is_empty() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(&addendum);
            }
        }
        if let Some(agent_prompt) = &agent.system_prompt {
            if !agent_prompt.is_empty() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(agent_prompt);
            }
        }
        // Level 1 skill disclosure — frozen per agent so authoring a skill
        // doesn't mutate the cached system-prompt prefix (and bust the cached
        // history) mid-conversation. Rebuilt from the live skill set only at a
        // refresh boundary (`section_refresh_turns` or compaction); reused
        // verbatim otherwise. Keyed by parent for forks so the fork/target
        // prefix stays byte-identical. `browse_skills` reads the live set, so
        // on-demand discovery is never stale.
        if self.skills_config.enabled {
            use crate::skills::prompt_cache;
            let key = agent
                .ephemeral_parent_id
                .as_deref()
                .unwrap_or(&agent.id)
                .to_string();
            if prompt_cache::needs_build(
                &self.skills_prompt_cache,
                &key,
                self.skills_config.section_refresh_turns,
            ) {
                // Only store on a successful list — a transient DB error leaves
                // the prior snapshot (or none) so the next turn retries rather
                // than freezing an empty section.
                if let Ok(skills) = db::list_skills(&self.pool).await {
                    let section = message_builder::build_skills_section(
                        &skills,
                        self.skills_config.max_in_system_prompt,
                    );
                    prompt_cache::store(&self.skills_prompt_cache, &key, section);
                }
            }
            if let Some(section) = prompt_cache::cached_section(&self.skills_prompt_cache, &key) {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(&section);
            }
        }
        let mut messages = vec![ChatMessage::system(system_prompt)];
        messages.extend(history);

        let repairs = repair_orphaned_tool_calls(&mut messages);
        if repairs > 0 {
            warn!(agent_id = %agent.id, count = repairs, "Repaired orphaned tool calls in history");
        }

        // Some providers (e.g. Moonshot/Kimi) emit tool_call ids shaped like
        // `functions.<name>:<index>`, which Anthropic's API rejects because
        // its `tool_use.id` validator is `^[a-zA-Z0-9_-]+$`. When an agent
        // swaps from a permissive provider to Anthropic, the stored ids
        // would otherwise wedge the next turn. Rewrite at the load
        // boundary so storage stays raw and swapping back preserves the
        // original ids.
        // Only Anthropic rejects ids outside `^[a-zA-Z0-9_-]+$`; every other
        // provider accepts its native id shapes, so gating on the turn's
        // resolved target adapter avoids wasted rewrites and misleading
        // "cross-provider" log noise on non-Anthropic canvases.
        let target_is_anthropic = matches!(
            genai::adapter::AdapterKind::from_model(self.model.as_str()),
            Ok(genai::adapter::AdapterKind::Anthropic)
        );
        let id_rewrites = sanitize_tool_call_ids_for_provider(&mut messages, target_is_anthropic);
        if id_rewrites > 0 {
            warn!(
                agent_id = %agent.id,
                count = id_rewrites,
                "Rewrote cross-provider tool_call ids to match Anthropic's strict pattern",
            );
        }

        // Append each batched message as its own distinct user turn, FIFO. Each
        // is idempotency-guarded on its own message_id so a re-dispatch after a
        // partial failure doesn't double-append already-persisted entries — and
        // a skipped item is dropped from the outgoing LLM messages too, since
        // the loaded `history` above already carries it.
        let to_append = select_batch_items_to_append(&self.pool, &agent.id, batch).await?;
        for &idx in &to_append {
            let item = &batch[idx];
            let message = &item.message;
            let filenames: Vec<String> = message
                .attachments
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|p| {
                    std::path::Path::new(p)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(p)
                        .to_string()
                })
                .collect();
            // History persists a filename-labelled placeholder copy (no base64 in
            // the DB / over SSE); the outgoing message keeps real binaries only for
            // adapters that can ingest them, else degrades non-image attachments to
            // a bash-extraction reference so a document part doesn't 400 the turn.
            // Uploads resolve by name under uploads_dir (no source_paths needed).
            let (user_msg_stripped, outgoing) = split_binary_message(
                item.user_parts.clone(),
                self.model.as_str(),
                &self.uploads_dir,
                &filenames,
                &[],
            );
            self.history_append_and_emit(
                &agent.id,
                &user_msg_stripped,
                Some(&message.id),
                &item.from_label,
            )
            .await?;
            messages.push(outgoing);
        }

        // Collapse adjacent user turns into one before the LLM call. The case
        // this exists for: a silent priority interrupt ended the prior turn
        // with no assistant output, so the new message sits directly after the
        // one the agent was answering — two consecutive user roles the provider
        // may reject. Content-blind by design (any adjacent user pair merges),
        // so the log doesn't claim a cause it can't observe here.
        let merges = coalesce_consecutive_user_messages(&mut messages);
        if merges > 0 {
            warn!(agent_id = %agent.id, count = merges, "Coalesced adjacent user turns before LLM call");
        }

        Ok(messages)
    }
}

/// Idempotency filter for the batched-turn append loop: return the indices of
/// `batch` (in FIFO order) whose message is not already in the agent's history.
/// A message already persisted from a prior partial attempt is skipped so a
/// re-dispatch neither double-appends its history row nor re-pushes it onto the
/// outgoing LLM messages.
async fn select_batch_items_to_append(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    batch: &[BatchItem],
) -> Result<Vec<usize>, ExecutorError> {
    let mut out = Vec::with_capacity(batch.len());
    for (idx, item) in batch.iter().enumerate() {
        if db::has_history_for_message(pool, agent_id, &item.message.id).await? {
            warn!(
                agent_id = %agent_id,
                message_id = %item.message.id,
                "Re-processing message (user message already in history from previous attempt)"
            );
            continue;
        }
        out.push(idx);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, MessageSender, MessageType};

    async fn mem_pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        pool
    }

    async fn make_agent(pool: &sqlx::SqlitePool) -> String {
        db::create_agent(pool, "alpha", None, None, None, None, None, None, false)
            .await
            .unwrap()
            .id
    }

    fn batch_item(message: db::Message) -> BatchItem {
        BatchItem {
            message,
            user_parts: Vec::new(),
            from_label: "user:u1:User One".to_string(),
        }
    }

    async fn user_msg(pool: &sqlx::SqlitePool, to: &str, payload: &str) -> db::Message {
        db::create_message(
            pool,
            &MessageSender::User("u1".into()),
            to,
            MessageType::Standard,
            None,
            payload,
            None,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn append_filter_keeps_all_fifo_when_none_persisted() {
        let pool = mem_pool().await;
        let agent = make_agent(&pool).await;
        let m0 = user_msg(&pool, &agent, "first").await;
        let m1 = user_msg(&pool, &agent, "second").await;
        let batch = vec![batch_item(m0), batch_item(m1)];

        let idxs = select_batch_items_to_append(&pool, &agent, &batch)
            .await
            .unwrap();
        assert_eq!(
            idxs,
            vec![0, 1],
            "every fresh message appends, in FIFO order"
        );
    }

    #[tokio::test]
    async fn append_filter_skips_already_persisted_message() {
        let pool = mem_pool().await;
        let agent = make_agent(&pool).await;
        let m0 = user_msg(&pool, &agent, "first").await;
        let m1 = user_msg(&pool, &agent, "second").await;

        // Simulate a prior partial attempt that already persisted the head's
        // history row. The re-dispatch must skip it (no double-append, and it
        // is also dropped from the outgoing LLM messages by the caller) while
        // still appending the sibling.
        db::append_history_message(
            &pool,
            &agent,
            &genai::chat::ChatMessage::user("first"),
            Some(&m0.id),
            Some("user:u1:User One"),
        )
        .await
        .unwrap();

        let batch = vec![batch_item(m0), batch_item(m1)];
        let idxs = select_batch_items_to_append(&pool, &agent, &batch)
            .await
            .unwrap();
        assert_eq!(
            idxs,
            vec![1],
            "persisted head skipped, sibling still appends"
        );
    }
}
