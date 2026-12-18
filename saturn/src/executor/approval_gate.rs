use crate::approval::{self, ApprovalCtx, CallScope, ClassifierModel, JudgeSource, OwnedApproval};
use crate::authorization::scout;
use crate::db::{self, Agent, AgentStatus};
use crate::interrupt::InterruptCause;
use crate::provider_keys::{ProviderKeys, ProviderName};
use crate::tools::ToolContext;
use genai::chat::ChatMessage;
use serde_json::Value;
use std::future::Future;
use std::sync::{Arc, RwLock};
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use super::ExecutorContext;

/// Live model registries a judge's routing and context window are read from.
#[derive(Clone)]
struct ModelState {
    keys: Arc<RwLock<ProviderKeys>>,
    overrides: Arc<RwLock<crate::config::ModelOverridesMap>>,
    context: Arc<RwLock<crate::config::ModelContextOverrides>>,
    discovered: Arc<RwLock<crate::model_discovery::DiscoveredModels>>,
    config: Arc<crate::config::Config>,
}

/// A classifier on `model` (a resolved genai name), or `None` without a key.
fn classifier_for(
    client: &genai::Client,
    state: &ModelState,
    model: &str,
    scout_effort: Option<&str>,
) -> Option<ClassifierModel> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let overrides = state.overrides.read().unwrap_or_else(|e| e.into_inner());
    if super::setup::check_provider_key_required(model, &state.keys, &overrides).is_some() {
        return None;
    }
    let provider = crate::config::resolve_dispatch_provider(&overrides, model);
    let endpoint = overrides
        .get(model)
        .and_then(|entry| entry.endpoint.clone());
    drop(overrides);
    let window = crate::dispatcher::known_context_window(
        model,
        &state.context.read().unwrap_or_else(|e| e.into_inner()),
        &state.discovered.read().unwrap_or_else(|e| e.into_inner()),
        &state.overrides.read().unwrap_or_else(|e| e.into_inner()),
    );
    let context_tokens = window.unwrap_or(
        if matches!(
            genai::adapter::AdapterKind::from_model(model),
            Ok(genai::adapter::AdapterKind::Ollama)
        ) {
            approval::classifier::OLLAMA_CONTEXT_TOKENS
        } else {
            approval::classifier::UNKNOWN_CONTEXT_TOKENS
        },
    );
    let mut classifier = ClassifierModel::new(client.clone(), model.to_string(), provider)
        .with_endpoint(endpoint.as_deref())
        .with_context_tokens(context_tokens);
    if let Some(effort) = scout_effort {
        let options = super::provider_chat_options(
            effort,
            provider,
            crate::config::model_supports_thinking_disable(model),
            model,
        );
        let options =
            super::with_openrouter_reasoning_off(options, effort, model, endpoint.as_deref());
        let extra = crate::config::anthropic_legacy_thinking_budget(model, effort);
        // Unknown windows already have a fixed conservative prompt cap.
        if let Some(window) = window {
            classifier.context_tokens = window.saturating_sub(extra as usize);
        }
        classifier.options = if endpoint
            .as_deref()
            .is_some_and(crate::codex_oauth::is_endpoint)
        {
            options
        } else {
            options.with_max_tokens(approval::classifier::MAX_OUTPUT_TOKENS + extra)
        };
        // Judge reasoning-off retries must not override a scout's effort.
        classifier.fallback = None;
    }
    Some(classifier)
}

fn jev(keys: &RwLock<ProviderKeys>) -> Option<Arc<dyn approval::Scorer>> {
    keys.read()
        .unwrap_or_else(|e| e.into_inner())
        .get(ProviderName::Jev)
        .map(|key| Arc::new(approval::JevClient::new(key.to_string())) as _)
}

fn scout_source(
    client: &genai::Client,
    state: &ModelState,
    tiers: &crate::config::ResolvedTiers,
    agent: &Agent,
) -> scout::Source {
    let binding = crate::skills::scout::binding(
        agent,
        agent.approval_scout_model.as_deref(),
        agent.approval_scout_reasoning_effort.as_deref(),
    );
    let model = crate::dispatcher::resolve_agent_model_binding(
        binding.model,
        binding.tier,
        &state.config,
        tiers,
    );
    let effort = crate::dispatcher::resolve_agent_binding_reasoning_effort(
        binding.effort,
        binding.model,
        binding.tier,
        &model,
        tiers,
        &state.discovered.read().unwrap_or_else(|e| e.into_inner()),
    );
    scout::Source {
        model: classifier_for(client, state, &model, Some(&effort)).map(|m| Arc::new(m) as _),
        jev: jev(&state.keys),
    }
}

/// Cheap tier (a resolved genai name), pinned-model resolver and Jev.
fn judges(client: &genai::Client, state: &ModelState, cheap_model: &str) -> JudgeSource {
    let cheap = classifier_for(client, state, cheap_model, None);
    let (client, resolve_state) = (client.clone(), state.clone());
    let resolve: approval::ModelResolver = Arc::new(move |id: &str| {
        let state = &resolve_state;
        let routable = state.config.pin_routable(
            &state.overrides.read().unwrap_or_else(|e| e.into_inner()),
            &state.discovered.read().unwrap_or_else(|e| e.into_inner()),
            id,
        );
        if !routable {
            return None;
        }
        let model = state.config.resolve_model(id);
        classifier_for(&client, state, &model, None)
            .map(|m| Arc::new(m) as Arc<dyn approval::Completer>)
    });
    JudgeSource {
        cheap: cheap.map(|m| Arc::new(m) as _),
        resolve: Some(resolve),
        jev: jev(&state.keys),
    }
}

/// Independent tool judges and recovery scouts with live keys and tiers.
pub fn launch_classifiers(
    client: genai::Client,
    keys: Arc<RwLock<ProviderKeys>>,
    overrides: Arc<RwLock<crate::config::ModelOverridesMap>>,
    context: Arc<RwLock<crate::config::ModelContextOverrides>>,
    discovered: Arc<RwLock<crate::model_discovery::DiscoveredModels>>,
    config: Arc<crate::config::Config>,
    tiers: Arc<RwLock<crate::config::ResolvedTiers>>,
) -> (approval::JudgeFactory, scout::Factory) {
    let state = ModelState {
        keys,
        overrides,
        context,
        discovered,
        config,
    };
    let scouts: scout::Factory = {
        let (tiers, client, state) = (tiers.clone(), client.clone(), state.clone());
        Arc::new(move |agent| {
            let tiers = tiers.read().unwrap_or_else(|e| e.into_inner()).clone();
            scout_source(&client, &state, &tiers, agent)
        })
    };
    (
        Arc::new(move || {
            let cheap = tiers
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .cheap
                .clone();
            judges(&client, &state, &cheap)
        }),
        scouts,
    )
}

impl ExecutorContext {
    fn model_state(&self) -> ModelState {
        ModelState {
            keys: self.provider_keys.clone(),
            overrides: self.models_overrides.clone(),
            context: self.model_context.clone(),
            discovered: self.discovered_models.clone(),
            config: self.config.clone(),
        }
    }

    pub(super) fn approval_scouts(&self) -> scout::Factory {
        let (client, state, tiers) = (
            self.client.clone(),
            self.model_state(),
            self.resolved_tiers.clone(),
        );
        Arc::new(move |agent| scout_source(&client, &state, &tiers, agent))
    }

    pub(crate) fn approval_judges(&self) -> JudgeSource {
        judges(
            &self.client,
            &self.model_state(),
            &self.resolved_tiers.cheap,
        )
    }

    pub(super) fn approval_ctx<'a>(
        &'a self,
        agent: &'a Agent,
        judges: &'a JudgeSource,
        transcript: &'a [ChatMessage],
        mcp_tools: &'a std::collections::HashMap<String, (String, String)>,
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
            path_additions: &self.tools_config.bash.user_path_additions,
            working_dir: self.tools_config.bash.working_dir.as_deref(),
            protected_paths: &self.protected_paths,
            judges,
            transcript,
            mcp_tools: Some(mcp_tools),
        }
    }

    pub(super) async fn judge_tool(
        &self,
        agent: &Agent,
        tool: &str,
        args: &Value,
        transcript: &[ChatMessage],
        mcp_tools: &std::collections::HashMap<String, (String, String)>,
        communication_reply: Option<&db::CommunicationReplyEvent>,
    ) -> (approval::Decision, CallScope) {
        let judges = self.approval_judges();
        let ctx = self.approval_ctx(agent, &judges, transcript, mcp_tools);
        Box::pin(approval::decide_scoped(
            &ctx,
            tool,
            args,
            communication_reply,
        ))
        .await
    }

    pub(super) async fn wait_for_write_approval(
        &self,
        agent: &Agent,
        user: &str,
        (id, call, expires): (Uuid, super::tool_approval_retry::DeniedWrite, Instant),
        tool_ctx: &ToolContext<'_>,
        transcript: &[ChatMessage],
        mcp_tools: &std::collections::HashMap<String, (String, String)>,
    ) -> Result<(super::tool_approval_retry::DeniedWrite, Instant), String> {
        let current = || async {
            tokio::time::timeout_at(expires, async {
                self.recheck_approved_write(agent, &call, tool_ctx, transcript, mcp_tools)
                    .await
                    && self.approval_actor_current(agent, user).await
                    && Instant::now() < expires
            })
            .await
            .unwrap_or(false)
        };
        if !current().await {
            return Err(
                "Tool approval unavailable: the actor, target, mode, or expiry changed".into(),
            );
        }
        let decision = {
            let _park =
                crate::skills::sync_wait::ParkGuard::new(self.sync_parked.clone(), id.to_string());
            crate::approval_requests::request(
                &self.pool,
                &self.events,
                agent,
                user,
                call.preview().to_string(),
                expires,
            )
            .await
        };
        use crate::approval_requests::Decision;
        match decision {
            Ok(Decision::AllowOnce) => {}
            Ok(Decision::Deny) => return Err("The user denied the blocked tool call".into()),
            Err(_) => return Err("Tool approval expired, was cancelled, or is unavailable".into()),
        }
        if !current().await {
            return Err("Approved call not run: the actor, target, mode, or expiry changed".into());
        }
        Ok((call, expires))
    }

    async fn approval_actor_current(&self, agent: &Agent, user: &str) -> bool {
        if !matches!(
            crate::approval_requests::recipient_is_current(
                &self.pool,
                &self.config.paths.canvas_id,
                user,
            )
            .await,
            Ok(true)
        ) {
            return false;
        }
        matches!(db::get_agent(&self.pool, &agent.id).await, Ok(Some(current))
            if current.status == AgentStatus::Executing
                && current.created_at == agent.created_at
                && current.workstream == agent.workstream
                && current.ephemeral_parent_id.is_none()
                && !current.is_skill_scout)
    }

    async fn recheck_approved_write(
        &self,
        agent: &Agent,
        call: &super::tool_approval_retry::DeniedWrite,
        tool_ctx: &crate::tools::ToolContext<'_>,
        transcript: &[ChatMessage],
        mcp_tools: &std::collections::HashMap<String, (String, String)>,
    ) -> bool {
        let judges = JudgeSource::default();
        let ctx = self.approval_ctx(agent, &judges, transcript, mcp_tools);
        approval::retry_write_target(&ctx, call.name, &call.args, call.pin.path()).await
            && call.target_is_current(tool_ctx).await
    }

    /// Owned gate for actions a running tool brokers on the agent's behalf.
    pub(super) fn approval_broker(
        &self,
        agent: &Agent,
        transcript: &[ChatMessage],
        mcp_tools: &std::collections::HashMap<String, (String, String)>,
    ) -> OwnedApproval {
        let judges = self.approval_judges();
        OwnedApproval::from_ctx(&self.approval_ctx(agent, &judges, transcript, mcp_tools))
    }
}

/// How one gated tool call ended.
pub(super) enum Admitted<T> {
    Done(T),
    Interrupted(InterruptCause),
}

/// Waits for the verdict, then rechecks the interrupt latch before `dispatch`
/// starts, so a Stop ready alongside the verdict never loses to the tool.
pub(super) async fn admit<S, T, F>(
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    verdict: impl Future<Output = Result<S, T>>,
    dispatch: impl FnOnce(S) -> F,
) -> Admitted<T>
where
    F: Future<Output = T>,
{
    let cause = |rx: &watch::Receiver<Option<InterruptCause>>| {
        (*rx.borrow()).expect("interrupt::signal must always send Some(cause)")
    };
    let verdict = tokio::select! {
        biased;
        verdict = verdict => verdict,
        _ = interrupt_rx.changed() => return Admitted::Interrupted(cause(interrupt_rx)),
    };
    if let Some(latched) = super::llm_retry::latched_interrupt(interrupt_rx) {
        return Admitted::Interrupted(latched);
    }
    let approved = match verdict {
        Ok(approved) => approved,
        Err(blocked) => return Admitted::Done(blocked),
    };
    // `biased` favors a finished tool over a same-tick interrupt.
    tokio::select! {
        biased;
        done = dispatch(approved) => Admitted::Done(done),
        _ = interrupt_rx.changed() => Admitted::Interrupted(cause(interrupt_rx)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(
        keys: &Arc<RwLock<ProviderKeys>>,
        overrides: &Arc<RwLock<crate::config::ModelOverridesMap>>,
        config: &Arc<crate::config::Config>,
    ) -> ModelState {
        ModelState {
            keys: keys.clone(),
            overrides: overrides.clone(),
            context: Default::default(),
            discovered: Default::default(),
            config: config.clone(),
        }
    }

    #[tokio::test]
    async fn a_stop_ready_with_the_verdict_never_starts_the_tool() {
        let started = std::cell::Cell::new(false);
        let dispatch = |()| {
            started.set(true);
            async { "ran" }
        };
        let (tx, mut rx) = watch::channel(None);
        tx.send(Some(InterruptCause::OperatorStop)).unwrap();
        let admitted = admit(&mut rx, std::future::ready(Ok(())), dispatch).await;
        assert!(matches!(
            admitted,
            Admitted::Interrupted(InterruptCause::OperatorStop)
        ));
        assert!(!started.get());
        let (_tx, mut quiet) = watch::channel(None);
        let ran = admit(
            &mut quiet,
            std::future::ready(Ok("scope")),
            |scope| async move { scope },
        )
        .await;
        assert!(matches!(ran, Admitted::Done("scope")));
        let blocked = admit(&mut quiet, std::future::ready(Err("no")), |()| async {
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
        let build = |cheap: &str| judges(&client, &state(&keys, &overrides, &config), cheap);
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

    #[tokio::test]
    async fn approval_scout_respects_subscription_and_thinking_output_limits() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(422))
            .mount(&server)
            .await;
        let url = server.uri();
        let client = genai::Client::builder()
            .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
                move |mut target: genai::ServiceTarget| {
                    target.auth = genai::resolver::AuthData::RequestOverride {
                        url: url.clone(),
                        headers: genai::Headers::from((
                            "authorization".to_string(),
                            "Bearer fixture".to_string(),
                        )),
                    };
                    Ok(target)
                },
            ))
            .build()
            .unwrap();
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        keys.write()
            .unwrap()
            .set(ProviderName::Anthropic, "fixture".into());
        let state = state(&keys, &Default::default(), &Default::default());
        let codex = "openai_resp::gpt-5.6";
        state.overrides.write().unwrap().insert(
            codex.into(),
            crate::config::ModelOverride {
                endpoint: Some(crate::codex_oauth::BASE_URL.into()),
                resolved_key: Some("fixture".into()),
                ..Default::default()
            },
        );
        for id in [codex, "claude-haiku-4-5"] {
            let model = classifier_for(&client, &state, id, Some("high")).unwrap();
            let prompt = approval::classifier::scout_prompt("classify", "input".into());
            assert!(approval::classifier::too_large_for(&model, &prompt)
                .await
                .is_none());
            assert!(approval::classifier::complete(&model, prompt)
                .await
                .is_err());
        }
        let requests = server.received_requests().await.unwrap();
        let responses: Value = requests[0].body_json().unwrap();
        assert_eq!(responses["stream"], true);
        assert!(responses.get("max_output_tokens").is_none());
        let anthropic: Value = requests[1].body_json().unwrap();
        let thinking = anthropic["thinking"]["budget_tokens"].as_u64().unwrap();
        assert!(anthropic["max_tokens"].as_u64().unwrap() > thinking);
    }

    #[test]
    fn judges_take_the_models_context_window() {
        let client = genai::Client::new().unwrap();
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        keys.write()
            .unwrap()
            .set(ProviderName::OpenAI, "sk-test".into());
        let overrides = Arc::new(RwLock::new(crate::config::ModelOverridesMap::new()));
        let config = Arc::new(crate::config::Config::default());
        let state = state(&keys, &overrides, &config);
        let window = |model: &str| {
            let source = judges(&client, &state, model);
            let pinned = source.resolve.as_ref().unwrap()(model).unwrap();
            (
                source.cheap.unwrap().context_tokens(),
                pinned.context_tokens(),
            )
        };
        let unknown = approval::classifier::UNKNOWN_CONTEXT_TOKENS;
        assert_eq!(window("gpt-4o"), (unknown, unknown));
        const SEEN: &str = "openai::gpt-discovered";
        state
            .discovered
            .write()
            .unwrap()
            .push(crate::model_discovery::DiscoveredModel {
                id: SEEN.into(),
                display_name: "GPT Discovered".into(),
                provider: ProviderName::OpenAI,
                max_input_tokens: Some(200_000),
                max_output_tokens: None,
                supports_thinking: None,
            });
        assert_eq!(window(SEEN), (200_000, 200_000));
        let small = crate::config::ModelContextOverride {
            max_tokens: Some(8_000),
            ..Default::default()
        };
        state
            .context
            .write()
            .unwrap()
            .insert("gpt-4o".into(), small);
        assert_eq!(window("gpt-4o"), (8_000, 8_000));
    }

    #[test]
    fn ollama_and_custom_opus_windows_need_the_operator() {
        let client = genai::Client::new().unwrap();
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        keys.write()
            .unwrap()
            .set(ProviderName::Anthropic, "sk-test".into());
        let overrides = Arc::new(RwLock::new(crate::config::ModelOverridesMap::new()));
        let config = Arc::new(crate::config::Config::default());
        let state = state(&keys, &overrides, &config);
        let cheap = |model: &str| {
            let source = judges(&client, &state, model);
            source.cheap.unwrap().context_tokens()
        };
        let ollama = "ollama::llama3.3";
        assert_eq!(cheap(ollama), approval::classifier::OLLAMA_CONTEXT_TOKENS);
        let set = crate::config::ModelContextOverride {
            max_tokens: Some(32_000),
            ..Default::default()
        };
        state.context.write().unwrap().insert(ollama.into(), set);
        assert_eq!(cheap(ollama), 32_000);
        let opus = "anthropic::claude-opus-4-8";
        assert_eq!(cheap(opus), 1_000_000);
        assert_eq!(
            cheap("x::claude-opus-4-8"),
            approval::classifier::OLLAMA_CONTEXT_TOKENS
        );
        keys.write()
            .unwrap()
            .set(ProviderName::OpenAI, "sk-test".into());
        assert_eq!(
            cheap("openai::claude-opus-4-8"),
            approval::classifier::UNKNOWN_CONTEXT_TOKENS
        );
        let custom = crate::config::ModelOverride {
            endpoint: Some("http://10.0.0.5/v1".into()),
            resolved_key: Some("k".into()),
            ..Default::default()
        };
        overrides.write().unwrap().insert(opus.into(), custom);
        assert_eq!(cheap(opus), approval::classifier::UNKNOWN_CONTEXT_TOKENS);
    }

    #[test]
    fn a_pin_whose_custom_provider_is_gone_is_refused_not_rerouted() {
        let client = genai::Client::new().unwrap();
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        keys.write()
            .unwrap()
            .set(ProviderName::OpenAI, "sk-test".into());
        let overrides = Arc::new(RwLock::new(crate::config::ModelOverridesMap::new()));
        let config = Arc::new(crate::config::Config::default());
        let source = judges(&client, &state(&keys, &overrides, &config), "gpt-4o");
        let resolve = source.resolve.as_ref().unwrap();
        assert!(resolve("gpt-4o").is_some());
        assert!(resolve("openai::private-model").is_none());
        let entry = crate::config::ModelOverride {
            endpoint: Some("http://10.0.0.5/v1".into()),
            resolved_key: Some("k".into()),
            ..Default::default()
        };
        overrides
            .write()
            .unwrap()
            .insert("openai::private-model".into(), entry);
        assert!(resolve("openai::private-model").is_some());
    }

    #[test]
    fn a_discovered_pin_the_settings_accept_is_routed() {
        let client = genai::Client::new().unwrap();
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        keys.write()
            .unwrap()
            .set(ProviderName::OpenAI, "sk-test".into());
        let overrides = Arc::new(RwLock::new(crate::config::ModelOverridesMap::new()));
        let discovered = Arc::new(RwLock::new(Vec::new()));
        let config = Arc::new(crate::config::Config::default());
        let state = ModelState {
            discovered: discovered.clone(),
            ..state(&keys, &overrides, &config)
        };
        let source = judges(&client, &state, "gpt-4o");
        let resolve = source.resolve.as_ref().unwrap();
        assert!(resolve("openai::gpt-discovered").is_none());
        discovered
            .write()
            .unwrap()
            .push(crate::model_discovery::DiscoveredModel {
                id: "openai::gpt-discovered".into(),
                display_name: "GPT Discovered".into(),
                provider: ProviderName::OpenAI,
                max_input_tokens: None,
                max_output_tokens: None,
                supports_thinking: None,
            });
        assert!(resolve("openai::gpt-discovered").is_some());
    }
}
