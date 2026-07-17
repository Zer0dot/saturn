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
    /// Step 3: assemble prompt+history+batch; each message is its own FIFO turn.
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
        let settings_addendum = db::get_setting(&self.pool, "system_prompt_addendum")
            .await
            .ok()
            .flatten();
        append_operator_paragraphs(
            &mut system_prompt,
            settings_addendum.as_deref(),
            self.workspace_config.mounts_note.as_deref(),
            agent.system_prompt.as_deref(),
        );
        // Skills section frozen per agent (fork = parent key) for prompt-cache stability.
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
                // Store only on success; a DB error retries next turn, not freeze-empty.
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

        // Anthropic rejects tool_use ids outside `^[a-zA-Z0-9_-]+$` (Kimi emits
        // `functions.<name>:<idx>`); rewritten at load, storage stays raw.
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

        // Skip messages a prior partial attempt persisted; loaded history has them.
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
            // History stores filename placeholders; outgoing keeps binaries only for
            // capable adapters, else degrades docs to a bash-extraction ref.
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

        // Merge adjacent user turns: a silent priority interrupt can leave two
        // consecutive user roles, which some providers reject. Content-blind.
        let merges = coalesce_consecutive_user_messages(&mut messages);
        if merges > 0 {
            warn!(agent_id = %agent.id, count = merges, "Coalesced adjacent user turns before LLM call");
        }

        Ok(messages)
    }
}

/// Append the operator-controlled prompt paragraphs in fixed order: global
/// settings addendum, operator mounts note, per-agent addendum. Each empty or
/// absent value is skipped so the prompt stays byte-identical when unset.
fn append_operator_paragraphs(
    prompt: &mut String,
    settings_addendum: Option<&str>,
    mounts_note: Option<&str>,
    agent_prompt: Option<&str>,
) {
    for section in [settings_addendum, mounts_note, agent_prompt]
        .into_iter()
        .flatten()
    {
        if !section.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(section);
        }
    }
}

/// Idempotency filter: FIFO indices of batch items not already in history.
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

    #[test]
    fn no_mounts_note_leaves_prompt_unchanged() {
        let mut prompt = String::from("BASE");
        append_operator_paragraphs(&mut prompt, None, None, None);
        assert_eq!(prompt, "BASE", "absent operator text must not touch prompt");

        let mut empty = String::from("BASE");
        append_operator_paragraphs(&mut empty, Some(""), Some(""), Some(""));
        assert_eq!(empty, "BASE", "empty operator text must not touch prompt");
    }

    #[test]
    fn mounts_note_appended_verbatim_as_paragraph() {
        let note = "Host dirs mounted at /data/workspace/docs (read-only).";
        let mut prompt = String::from("BASE");
        append_operator_paragraphs(&mut prompt, None, Some(note), None);
        assert_eq!(prompt, format!("BASE\n\n{note}"));
    }

    #[test]
    fn mounts_note_coexists_with_settings_and_agent_addenda() {
        let mut prompt = String::from("BASE");
        append_operator_paragraphs(&mut prompt, Some("SETTINGS"), Some("MOUNTS"), Some("AGENT"));
        assert_eq!(
            prompt, "BASE\n\nSETTINGS\n\nMOUNTS\n\nAGENT",
            "order is settings addendum, mounts note, per-agent prompt"
        );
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

        // Prior partial attempt already persisted the head's history row.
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
