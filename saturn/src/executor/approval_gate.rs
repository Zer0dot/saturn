use crate::approval::{self, ApprovalCtx, ClassifierModel, OwnedApproval};
use crate::db::Agent;
use genai::chat::ChatMessage;
use serde_json::Value;

use super::ExecutorContext;

impl ExecutorContext {
    /// Cheap-tier classifier, or `None` when it has no usable key.
    fn approval_classifier(&self) -> Option<ClassifierModel> {
        let model = self.resolved_tiers.cheap.trim();
        if model.is_empty() {
            return None;
        }
        let overrides = self
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if super::setup::check_provider_key_required(model, &self.provider_keys, &overrides)
            .is_some()
        {
            return None;
        }
        let provider = crate::config::resolve_dispatch_provider(&overrides, model);
        drop(overrides);
        Some(ClassifierModel::new(
            self.client.clone(),
            model.to_string(),
            provider,
        ))
    }

    fn approval_ctx<'a>(
        &'a self,
        agent: &'a Agent,
        classifier: Option<&'a ClassifierModel>,
        transcript: &'a [ChatMessage],
    ) -> ApprovalCtx<'a> {
        ApprovalCtx {
            pool: &self.pool,
            events: &self.events,
            agent_id: &agent.id,
            parent_id: agent.ephemeral_parent_id.as_deref(),
            role: agent.system_prompt.as_deref().unwrap_or(&agent.title),
            native_default: self.selfhost_native,
            workspace_dir: self.workspace_dir.as_deref(),
            shared_dir: self.shared_dir.as_deref(),
            uploads_dir: &self.uploads_dir,
            mount_dirs: &self.workspace_config.mount_dirs,
            working_dir: self.tools_config.bash.working_dir.as_deref(),
            protected_paths: &self.protected_paths,
            classifier,
            transcript,
        }
    }

    /// Auto-mode verdict for one call; `Some` is the tool error to return.
    pub(super) async fn approval_block(
        &self,
        agent: &Agent,
        tool: &str,
        args: &Value,
        transcript: &[ChatMessage],
    ) -> Option<String> {
        let classifier = self.approval_classifier();
        let ctx = self.approval_ctx(agent, classifier.as_ref(), transcript);
        approval::decide(&ctx, tool, args).await.blocked_message()
    }

    /// Owned gate for actions a running tool brokers on the agent's behalf.
    pub(super) fn approval_broker(
        &self,
        agent: &Agent,
        transcript: &[ChatMessage],
    ) -> OwnedApproval {
        let classifier = self.approval_classifier();
        OwnedApproval::from_ctx(&self.approval_ctx(agent, classifier.as_ref(), transcript))
    }
}
