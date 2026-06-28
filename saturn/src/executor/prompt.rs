use crate::db::{self, Agent, Message};
use crate::github_app::GithubAuth;
use genai::chat::{ChatMessage, ContentPart};
use tracing::warn;

use super::message_builder::{self, build_system_prompt, split_binary_message};
use super::utilities::{
    coalesce_consecutive_user_messages, repair_orphaned_tool_calls,
    sanitize_tool_call_ids_for_provider,
};
use super::{ExecutorContext, ExecutorError};

impl ExecutorContext {
    /// Step 3: Assemble the full message history for the LLM call.
    /// Includes system prompt, history (reloaded if compacted), orphan repair,
    /// and saving the current user message.
    pub(super) async fn build_message_history(
        &self,
        agent: &Agent,
        message: &Message,
        user_parts: Vec<ContentPart>,
        from_label: &str,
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

        let already_in_history =
            db::has_history_for_message(&self.pool, &agent.id, &message.id).await?;
        if already_in_history {
            warn!(
                agent_id = %agent.id,
                message_id = %message.id,
                "Re-processing message (user message already in history from previous attempt)"
            );
        } else {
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
                user_parts,
                self.model.as_str(),
                &self.uploads_dir,
                &filenames,
                &[],
            );
            self.history_append_and_emit(
                &agent.id,
                &user_msg_stripped,
                Some(&message.id),
                from_label,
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
