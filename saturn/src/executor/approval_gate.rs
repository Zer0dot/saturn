use crate::approval::{self, ApprovalCtx, ClassifierModel, JudgeSource, OwnedApproval};
use crate::db::Agent;
use crate::interrupt::InterruptCause;
use crate::provider_keys::{ProviderKeys, ProviderName};
use genai::chat::ChatMessage;
use serde_json::Value;
use std::future::Future;
use std::sync::{Arc, RwLock};
use tokio::sync::watch;

use super::ExecutorContext;

/// A classifier on `model` (a resolved genai name), or `None` without a key.
fn classifier_for(
    client: &genai::Client,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    models_overrides: &RwLock<crate::config::ModelOverridesMap>,
    model: &str,
) -> Option<ClassifierModel> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let overrides = models_overrides.read().unwrap_or_else(|e| e.into_inner());
    if super::setup::check_provider_key_required(model, provider_keys, &overrides).is_some() {
        return None;
    }
    let provider = crate::config::resolve_dispatch_provider(&overrides, model);
    drop(overrides);
    Some(ClassifierModel::new(
        client.clone(),
        model.to_string(),
        provider,
    ))
}

/// Cheap tier (a resolved genai name), pinned-model resolver and Jev.
fn judges(
    client: &genai::Client,
    keys: &Arc<RwLock<ProviderKeys>>,
    overrides: &Arc<RwLock<crate::config::ModelOverridesMap>>,
    config: &Arc<crate::config::Config>,
    cheap_model: &str,
) -> JudgeSource {
    let cheap = classifier_for(client, keys, overrides, cheap_model);
    let (client, resolve_keys, overrides, config) = (
        client.clone(),
        keys.clone(),
        overrides.clone(),
        config.clone(),
    );
    let resolve: approval::ModelResolver = Arc::new(move |id: &str| {
        let model = config.resolve_model(id);
        classifier_for(&client, &resolve_keys, &overrides, &model)
            .map(|m| Arc::new(m) as Arc<dyn approval::Completer>)
    });
    let jev = keys
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(ProviderName::Jev)
        .map(|key| Arc::new(approval::JevClient::new(key.to_string())) as _);
    JudgeSource {
        cheap: cheap.map(|m| Arc::new(m) as _),
        resolve: Some(resolve),
        jev,
    }
}

/// Judges for launch re-judgments, read live from the shared keys and tiers.
pub fn launch_judges(
    client: genai::Client,
    keys: Arc<RwLock<ProviderKeys>>,
    overrides: Arc<RwLock<crate::config::ModelOverridesMap>>,
    config: Arc<crate::config::Config>,
    tiers: Arc<RwLock<crate::config::ResolvedTiers>>,
) -> Arc<dyn Fn() -> JudgeSource + Send + Sync> {
    Arc::new(move || {
        let cheap = tiers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cheap
            .clone();
        judges(&client, &keys, &overrides, &config, &cheap)
    })
}

impl ExecutorContext {
    fn approval_judges(&self) -> JudgeSource {
        judges(
            &self.client,
            &self.provider_keys,
            &self.models_overrides,
            &self.config,
            &self.resolved_tiers.cheap,
        )
    }

    fn approval_ctx<'a>(
        &'a self,
        agent: &'a Agent,
        judges: &'a JudgeSource,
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
            judges,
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
        let judges = self.approval_judges();
        let ctx = self.approval_ctx(agent, &judges, transcript);
        approval::decide(&ctx, tool, args).await.blocked_message()
    }

    /// Owned gate for actions a running tool brokers on the agent's behalf.
    pub(super) fn approval_broker(
        &self,
        agent: &Agent,
        transcript: &[ChatMessage],
    ) -> OwnedApproval {
        let judges = self.approval_judges();
        OwnedApproval::from_ctx(&self.approval_ctx(agent, &judges, transcript))
    }
}

/// How one gated tool call ended.
pub(super) enum Admitted<T> {
    Done(T),
    Interrupted(InterruptCause),
}

/// Waits for the verdict, then rechecks the interrupt latch before `dispatch`
/// starts, so a Stop ready alongside the verdict never loses to the tool.
pub(super) async fn admit<T, F>(
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    verdict: impl Future<Output = Option<T>>,
    dispatch: impl FnOnce() -> F,
) -> Admitted<T>
where
    F: Future<Output = T>,
{
    let cause = |rx: &watch::Receiver<Option<InterruptCause>>| {
        (*rx.borrow()).expect("interrupt::signal must always send Some(cause)")
    };
    let blocked = tokio::select! {
        biased;
        blocked = verdict => blocked,
        _ = interrupt_rx.changed() => return Admitted::Interrupted(cause(interrupt_rx)),
    };
    if let Some(latched) = super::llm_retry::latched_interrupt(interrupt_rx) {
        return Admitted::Interrupted(latched);
    }
    if let Some(blocked) = blocked {
        return Admitted::Done(blocked);
    }
    // `biased` favors a finished tool over a same-tick interrupt.
    tokio::select! {
        biased;
        done = dispatch() => Admitted::Done(done),
        _ = interrupt_rx.changed() => Admitted::Interrupted(cause(interrupt_rx)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_ready_with_the_verdict_never_starts_the_tool() {
        let started = std::cell::Cell::new(false);
        let dispatch = || {
            started.set(true);
            async { "ran" }
        };
        let (tx, mut rx) = watch::channel(None);
        tx.send(Some(InterruptCause::OperatorStop)).unwrap();
        let admitted = admit(&mut rx, std::future::ready(None), dispatch).await;
        assert!(matches!(
            admitted,
            Admitted::Interrupted(InterruptCause::OperatorStop)
        ));
        assert!(!started.get());
        let (_tx, mut quiet) = watch::channel(None);
        let ran = admit(&mut quiet, std::future::ready(None), || async { "ran" }).await;
        assert!(matches!(ran, Admitted::Done("ran")));
        let blocked = admit(&mut quiet, std::future::ready(Some("no")), || async {
            "ran"
        })
        .await;
        assert!(matches!(blocked, Admitted::Done("no")));
    }

    #[test]
    fn judges_follow_the_stored_keys() {
        let client = genai::Client::new().unwrap();
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        let overrides = Arc::new(RwLock::new(Default::default()));
        let config = Arc::new(crate::config::Config::default());
        let build = |cheap: &str| judges(&client, &keys, &overrides, &config, cheap);
        let none = build("claude-haiku-4-5");
        assert!(none.cheap.is_none() && none.jev.is_none());
        keys.write()
            .unwrap()
            .set(ProviderName::Anthropic, "sk-test".into());
        keys.write().unwrap().set(ProviderName::Jev, "jev-k".into());
        let set = build("claude-haiku-4-5");
        assert_eq!(set.cheap.as_ref().unwrap().model(), "claude-haiku-4-5");
        assert!(set.jev.is_some());
        assert!(build(" ").cheap.is_none());
        let resolve = set.resolve.as_ref().unwrap();
        assert!(resolve("claude-haiku-4-5").is_some());
        assert!(resolve("gpt-4o").is_none(), "no OpenAI key");
        keys.write().unwrap().remove(ProviderName::Jev);
        assert!(build("claude-haiku-4-5").jev.is_none());
    }
}
