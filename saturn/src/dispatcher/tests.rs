use super::*;

#[test]
fn attachment_errors_halt_with_the_actionable_local_message() {
    let detail = "Anthropic cannot read attachment 'archive.tar.gz'; convert it to PDF";
    let error = crate::executor::ExecutorError::Attachment(detail.to_string());
    assert_eq!(halt_message_for_error(&error).as_deref(), Some(detail));
}

#[test]
fn resolve_agent_model_with_builtin_id_resolves_via_config() {
    // `kimi-k3` must resolve to `openai::kimi-k3` before genai sees it, or
    // AdapterKind::from_model defaults to Ollama.
    let cfg = Config::default();
    let out = resolve_agent_model(Some("kimi-k3"), &cfg, "default-fallback");
    assert_eq!(out, "openai::kimi-k3");
}

#[test]
fn parked_sync_callers_do_not_consume_dispatch_slots() {
    // A caller parked on a sync skill stays `executing` but mustn't occupy a
    // slot its own fork needs (else deadlock); no parking → normal accounting.
    assert_eq!(available_dispatch_slots(5, 0, 0), 5);
    assert_eq!(available_dispatch_slots(5, 3, 0), 2);
    // All slots full of parked callers → all freed for their forks (else
    // the forks never dispatch and every caller times out).
    assert_eq!(available_dispatch_slots(5, 5, 5), 5);
    // Mixed: 5 executing = 1 computing fork + 4 parked callers → 4 freed.
    assert_eq!(available_dispatch_slots(5, 5, 4), 4);
    // Saturating: more parked than executing (transient races) → no underflow.
    assert_eq!(available_dispatch_slots(5, 2, 9), 5);
    // Saturating: more executing than the cap (forks counted) → zero, not panic.
    assert_eq!(available_dispatch_slots(5, 8, 0), 0);
}

fn ready(id: &str, user_priority: bool) -> ReadyAgent {
    ReadyAgent {
        agent: Agent {
            id: id.to_string(),
            title: id.to_string(),
            role: None,
            workstream: None,
            status: AgentStatus::Idle,
            last_activity: 0,
            parent_id: None,
            idle_timeout_secs: None,
            system_prompt: None,
            model: None,
            model_tier: None,
            reasoning_effort: None,
            created_at: 0,
            auto_terminate_after_callback: false,
            spawn_callback_id: None,
            ephemeral_parent_id: None,
            ephemeral_history_snapshot_rowid: None,
            error_message: None,
            is_skill_scout: false,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            tool_scout_model: None,
            tool_scout_reasoning_effort: None,
            approval_scout_model: None,
            approval_scout_reasoning_effort: None,
            avatar_path: None,
            avatar_source_path: None,
            avatar_transform: None,
        },
        user_priority,
    }
}

fn batch_ids(ready_list: Vec<ReadyAgent>, slots: usize) -> Vec<String> {
    select_dispatch_batch(ready_list, slots, |r| r.user_priority)
        .into_iter()
        .map(|r| r.agent.id)
        .collect()
}

/// Pins the cap bypass: a user priority message must dispatch even when
/// every slot is taken — the saturated-canvas "sent but nothing happens" bug.
#[test]
fn user_priority_dispatches_with_zero_slots() {
    assert_eq!(batch_ids(vec![ready("u", true)], 0), ["u"]);
}

/// Machine-generated urgent (agent sends, schedule fires) must NOT bypass
/// the cap — unbounded trigger fan-out would swamp the host.
#[test]
fn non_user_urgent_respects_zero_slots() {
    assert!(batch_ids(vec![ready("a", false)], 0).is_empty());
    assert!(batch_ids(vec![ready("n", false)], 0).is_empty());
}

#[test]
fn capped_agents_fill_slots_in_ready_order() {
    let list = vec![ready("a", false), ready("b", false), ready("c", false)];
    assert_eq!(batch_ids(list, 2), ["a", "b"]);
}

#[test]
fn bypass_and_capped_combine_without_double_spending_slots() {
    // "u" rides the bypass; both capped agents still fit in the 2 slots.
    let list = vec![ready("a", false), ready("u", true), ready("b", false)];
    assert_eq!(batch_ids(list, 2), ["u", "a", "b"]);
}

async fn memory_pool() -> SqlitePool {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(":memory:")
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("in-memory pool");
    crate::db::run_migrations(&pool).await.expect("migrations");
    pool
}

#[tokio::test]
async fn held_expiry_cleanup_does_not_block_unrelated_ready_admission() {
    let pool = memory_pool().await;
    crate::db::ensure_system_user(&pool).await.unwrap();
    let victim = db::create_agent(
        &pool,
        "expired",
        None,
        None,
        Some(1),
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE agents SET last_activity = 0 WHERE id = ?")
        .bind(&victim.id)
        .execute(&pool)
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let workspace = crate::config::WorkspaceConfig {
        enabled: true,
        root: root.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let (events, _) = broadcast::channel(16);
    let held_cleanup = crate::workspace::lock_agent_workspace(&victim.id).await;
    let worker = maintenance::spawn_idle_expiry_worker(
        pool.clone(),
        events,
        workspace,
        interrupts.clone(),
        1,
    );
    // The held workspace fence deliberately stops expiry before its CAS;
    // unrelated dispatch must still progress while the owned worker waits.
    tokio::task::yield_now().await;
    assert!(
        !worker.is_finished(),
        "the workspace gate must still hold cleanup"
    );
    let live = db::create_agent(&pool, "ready", None, None, Some(0), None, None, None, false)
        .await
        .unwrap();
    db::create_message(
        &pool,
        &db::MessageSender::System,
        &live.id,
        db::MessageType::Standard,
        db::Urgency::Normal,
        None,
        "work",
        None,
        None,
    )
    .await
    .unwrap();
    let candidates = tokio::time::timeout(
        Duration::from_secs(5),
        db::list_ready_agent_candidates(&pool),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(candidates.len(), 1);
    let selected = select_dispatch_batch(candidates, 1, |r| r.user_priority);
    let turn = tokio::time::timeout(
        Duration::from_secs(5),
        claim_dispatch_turn(&pool, &interrupts, &selected[0].id),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        turn.is_some(),
        "ready admission must progress before cleanup is released"
    );
    assert!(!worker.is_finished());
    drop(held_cleanup);
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn thin_candidates_keep_human_priority_bypass_at_zero_slots() {
    let candidates = vec![
        db::ReadyAgentCandidate {
            id: "machine".into(),
            user_priority: false,
        },
        db::ReadyAgentCandidate {
            id: "human".into(),
            user_priority: true,
        },
    ];
    let batch = select_dispatch_batch(candidates, 0, |r| r.user_priority);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, "human");
}

fn test_turn_deps(
    pool: SqlitePool,
    config: Arc<Config>,
    model_context: Arc<std::sync::RwLock<crate::config::ModelContextOverrides>>,
) -> TurnDeps {
    let provider_keys = Arc::new(std::sync::RwLock::new(
        crate::provider_keys::ProviderKeys::empty(),
    ));
    let models_overrides = Arc::new(std::sync::RwLock::new(
        crate::config::ModelOverridesMap::new(),
    ));
    let (events, _) = broadcast::channel::<SystemEvent>(16);
    TurnDeps {
        pool: pool.clone(),
        config,
        events,
        protected_paths: Arc::new(ProtectedPaths::from_config(&[])),
        client: crate::config::build_client(models_overrides.clone(), provider_keys.clone()),
        interrupt_map: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        credential_key: Arc::new(crate::credentials::CredentialKey::from_secret(
            "test_cred_key_test_cred_key_test_cred_key_00000000",
        )),
        mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
        demos: Default::default(),
        watcher: crate::watcher::WatcherRuntime::new(),
        provider_keys,
        models_overrides,
        model_context,
        discovered_models: Arc::new(std::sync::RwLock::new(Vec::new())),
        scout_tracker: crate::skills::scout::new_tracker(),
        skills_prompt_cache: crate::skills::prompt_cache::new_cache(),
        sync_parked: crate::skills::sync_wait::new_parked(),
        github_token_cache: crate::github_app::GithubTokenCache::new(),
    }
}

/// A settings write through the shared `model_context` Arc must land in
/// the very next turn's `ExecutorContext.context_config` — reverting the
/// wiring to the global `config.context` fails here.
#[tokio::test]
async fn model_context_write_reaches_next_turn_executor_context() {
    let pool = memory_pool().await;
    let agent = crate::db::create_agent(
        &pool,
        "Turn",
        None,
        None,
        None,
        None,
        Some("kimi-k2.6"),
        None,
        false,
    )
    .await
    .expect("create agent");

    let config = Arc::new(Config::default());
    let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .expect("tiers");
    let model_context = Arc::new(std::sync::RwLock::new(
        crate::config::ModelContextOverrides::new(),
    ));
    let deps = test_turn_deps(pool, config.clone(), model_context.clone());
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    });

    let ctx = build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
    assert_eq!(*ctx.model, "openai::kimi-k2.6");
    assert_eq!(ctx.context_config, config.context);
    assert_eq!(ctx.max_output_override, None);

    // Settings-API-style write via a clone of the same Arc (AppState's view).
    model_context.write().unwrap().insert(
        "openai::kimi-k2.6".to_string(),
        crate::config::ModelContextOverride {
            max_tokens: Some(131_072),
            compact_threshold: Some(100_000),
            retain_percent: Some(20),
            max_output_tokens: Some(16_000),
        },
    );

    let ctx = build_turn_context(&deps, &agent, tiers, sandbox, None, None);
    assert_eq!(ctx.context_config.max_tokens, 131_072);
    assert_eq!(ctx.max_output_override, Some(16_000));
    assert_eq!(ctx.context_config.compact_threshold, 100_000);
    assert_eq!(ctx.context_config.compact_tail_tokens, 20_000);
}

/// The output reservation is only ever as good as this wiring: hardcode
/// `max_output_tokens: None` here and every turn silently reverts to the
/// adapter's 64K/128K default, with no other test noticing.
#[tokio::test]
async fn turn_context_carries_the_discovered_output_cap() {
    let pool = memory_pool().await;
    let agent = crate::db::create_agent(
        &pool,
        "capped",
        None,
        None,
        None,
        None,
        Some("claude-opus-4-8"),
        None,
        false,
    )
    .await
    .expect("create agent");

    let config = Arc::new(Config::default());
    let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .expect("tiers");
    let model_context = Arc::new(std::sync::RwLock::new(
        crate::config::ModelContextOverrides::new(),
    ));
    let deps = test_turn_deps(pool, config.clone(), model_context);
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    });

    // Undiscovered: the static registry cap still has to reach the turn.
    let ctx = build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
    assert_eq!(ctx.max_output_tokens, Some(128_000));

    deps.discovered_models
        .write()
        .unwrap()
        .push(crate::model_discovery::DiscoveredModel {
            id: "claude-opus-4-8".to_string(),
            display_name: "Claude Opus".to_string(),
            provider: crate::provider_keys::ProviderName::Anthropic,
            max_input_tokens: Some(1_000_000),
            max_output_tokens: Some(64_000),
            supports_thinking: None,
        });

    // Discovery wins: it can correct a registry row the provider moved.
    let ctx = build_turn_context(&deps, &agent, tiers, sandbox, None, None);
    assert_eq!(ctx.max_output_tokens, Some(64_000));
}

#[tokio::test]
async fn turn_context_picks_up_new_discovery_limits_and_thinking_together() {
    let pool = memory_pool().await;
    let agent = crate::db::create_agent(
        &pool,
        "uncapped",
        None,
        None,
        None,
        None,
        Some("anthropic::claude-test"),
        None,
        false,
    )
    .await
    .expect("create agent");

    let config = Arc::new(Config::default());
    let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .expect("tiers");
    let model_context = Arc::new(std::sync::RwLock::new(
        crate::config::ModelContextOverrides::new(),
    ));
    let deps = test_turn_deps(pool, config, model_context);
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    });

    let next_turn =
        || build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
    let ctx = next_turn();
    assert_eq!(ctx.max_output_tokens, None);
    assert_eq!(ctx.reasoning_effort.as_str(), "medium");

    let mut latest = reported("claude-test-20260510", 280_000, 24_000);
    latest.supports_thinking = Some(false);
    *deps.discovered_models.write().unwrap() =
        vec![latest, reported("claude-test-20260401", 128_000, 12_000)];
    let ctx = next_turn();
    assert_eq!(ctx.context_config.max_tokens, 280_000);
    assert_eq!(ctx.max_output_tokens, Some(24_000));
    assert!(ctx.reasoning_effort.is_empty());

    deps.discovered_models
        .write()
        .unwrap()
        .push(reported("claude-test", 380_000, 48_000));
    let ctx = next_turn();
    assert_eq!(ctx.context_config.max_tokens, 380_000);
    assert_eq!(ctx.max_output_tokens, Some(48_000));
    assert_eq!(ctx.reasoning_effort.as_str(), "medium");
}

#[test]
fn agent_gets_context_override_stored_under_namespaced_model() {
    // Override stored under the resolved namespaced key must reach an
    // agent whose stored model is the bare built-in id — same pipeline.
    let cfg = Config::default();
    let mut overrides = crate::config::ModelContextOverrides::new();
    overrides.insert(
        cfg.resolve_model("kimi-k2.6"),
        crate::config::ModelContextOverride {
            max_tokens: Some(131_072),
            compact_threshold: Some(100_000),
            retain_percent: Some(20),
            max_output_tokens: None,
        },
    );

    let agent_model = resolve_agent_model(Some("kimi-k2.6"), &cfg, "default-fallback");
    let eff = resolve_agent_context_config(&agent_model, &overrides, &Vec::new(), &cfg.context);
    assert_eq!(eff.max_tokens, 131_072);
    assert_eq!(eff.compact_threshold, 100_000);
    assert_eq!(eff.compact_tail_tokens, 20_000);
}

#[test]
fn unoverridden_model_outside_a_known_family_gets_global_context_config() {
    let cfg = Config::default();
    let overrides = crate::config::ModelContextOverrides::new();
    let agent_model = resolve_agent_model(Some("claude-sonnet-4-6"), &cfg, "default-fallback");
    let eff = resolve_agent_context_config(&agent_model, &overrides, &Vec::new(), &cfg.context);
    assert_eq!(eff, cfg.context);
}

fn reported(id: &str, window: usize, output: usize) -> crate::model_discovery::DiscoveredModel {
    crate::model_discovery::DiscoveredModel {
        id: id.to_string(),
        display_name: id.to_string(),
        provider: crate::provider_keys::ProviderName::Anthropic,
        max_input_tokens: Some(window),
        max_output_tokens: Some(output),
        supports_thinking: None,
    }
}

#[test]
fn context_window_precedence_runs_override_key_discovery_family_global() {
    let cfg = Config::default();
    let model = "anthropic::claude-opus-5-5";
    let none = crate::config::ModelContextOverrides::new();
    let resolve = |overrides: &crate::config::ModelContextOverrides,
                   discovered: &crate::model_discovery::DiscoveredModels| {
        resolve_agent_context_config(model, overrides, discovered, &cfg.context)
    };

    // Nothing reported: the claude-opus-* family default, compacting at
    // the 400k Claude cap.
    let eff = resolve(&none, &Vec::new());
    assert_eq!(eff.max_tokens, 1_000_000);
    assert_eq!(eff.compact_threshold, 400_000);

    let discovered = vec![reported("claude-opus-5-5", 300_000, 64_000)];
    let eff = resolve(&none, &discovered);
    assert_eq!(eff.max_tokens, 300_000);

    // An override beats every reported window.
    let overrides = crate::config::ModelContextOverrides::from([(
        model.to_string(),
        crate::config::ModelContextOverride {
            max_tokens: Some(150_000),
            ..Default::default()
        },
    )]);
    let eff = resolve(&overrides, &discovered);
    assert_eq!(eff.max_tokens, 150_000);
    assert_eq!(
        eff.compact_threshold,
        crate::config::discovered_threshold(150_000)
    );
}

#[test]
fn context_override_matches_either_spelling_and_exact_key_wins() {
    let cfg = Config::default();
    let window = |max| crate::config::ModelContextOverride {
        max_tokens: Some(max),
        ..Default::default()
    };
    let resolve = |overrides: &crate::config::ModelContextOverrides, model: &str| {
        resolve_agent_context_config(model, overrides, &Vec::new(), &cfg.context).max_tokens
    };
    let bare = crate::config::ModelContextOverrides::from([(
        "claude-opus-5-5".to_string(),
        window(300_000),
    )]);
    assert_eq!(resolve(&bare, "anthropic::claude-opus-5-5"), 300_000);
    let namespaced = crate::config::ModelContextOverrides::from([(
        "anthropic::claude-sonnet-4-6".to_string(),
        window(400_000),
    )]);
    assert_eq!(resolve(&namespaced, "claude-sonnet-4-6"), 400_000);
    let both = crate::config::ModelContextOverrides::from([
        ("claude-opus-5-5".to_string(), window(300_000)),
        ("anthropic::claude-opus-5-5".to_string(), window(500_000)),
    ]);
    assert_eq!(resolve(&both, "anthropic::claude-opus-5-5"), 500_000);
    assert_eq!(resolve(&both, "claude-opus-5-5"), 300_000);
    // Only the same adapter's spelling: genai routes the bare id to
    // Anthropic, so `openai::claude-…` is a different model.
    assert_eq!(resolve(&bare, "openai::claude-opus-5-5"), 1_000_000);
    assert_eq!(resolve(&bare, "x::claude-opus-4-8"), 1_000_000);
}

#[test]
fn context_override_resolves_per_field_across_spellings() {
    let cfg = Config::default();
    // Bare max 300k, then a retain-only override on the managed key: the
    // blank max inherits the bare 300k, not the 1M family default.
    let overrides = crate::config::ModelContextOverrides::from([
        (
            "claude-opus-5-5".to_string(),
            crate::config::ModelContextOverride {
                max_tokens: Some(300_000),
                compact_threshold: Some(250_000),
                ..Default::default()
            },
        ),
        (
            "anthropic::claude-opus-5-5".to_string(),
            crate::config::ModelContextOverride {
                compact_threshold: Some(200_000),
                retain_percent: Some(20),
                ..Default::default()
            },
        ),
    ]);
    let eff = resolve_agent_context_config(
        "anthropic::claude-opus-5-5",
        &overrides,
        &Vec::new(),
        &cfg.context,
    );
    assert_eq!(eff.max_tokens, 300_000);
    assert_eq!(eff.compact_threshold, 200_000, "exact field wins");
    assert_eq!(eff.compact_tail_tokens, 40_000);
    let eff =
        resolve_agent_context_config("claude-opus-5-5", &overrides, &Vec::new(), &cfg.context);
    assert_eq!(
        (
            eff.max_tokens,
            eff.compact_threshold,
            eff.compact_tail_tokens
        ),
        (300_000, 250_000, 50_000)
    );
}

#[tokio::test]
async fn turn_context_matches_the_bare_discovery_for_namespaced_opus() {
    let pool = memory_pool().await;
    let model = "anthropic::claude-opus-5-5";
    let agent = crate::db::create_agent(
        &pool,
        "discovery capped",
        None,
        None,
        None,
        None,
        Some(model),
        None,
        false,
    )
    .await
    .expect("create agent");
    let config = Arc::new(Config::default());
    let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .expect("tiers");
    let deps = test_turn_deps(pool, config, Default::default());
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    });

    let ctx = build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
    assert_eq!(ctx.max_output_tokens, None);
    assert_eq!(ctx.context_config.max_tokens, 1_000_000);

    deps.discovered_models
        .write()
        .unwrap()
        .push(reported("claude-opus-5-5", 600_000, 32_000));
    let ctx = build_turn_context(&deps, &agent, tiers, sandbox, None, None);
    assert_eq!(ctx.max_output_tokens, Some(32_000));
    assert_eq!(ctx.context_config.max_tokens, 600_000);
}

#[test]
fn agent_gets_discovered_context_seed_for_its_model() {
    // Model ids resolve before context resolution, so an agent picks up
    // metadata discovered under the id it dispatches as.
    let cfg = Config::default();
    let overrides = crate::config::ModelContextOverrides::new();
    let discovered = vec![crate::model_discovery::DiscoveredModel {
        id: cfg.resolve_model("claude-opus-4-8"),
        display_name: "Claude Opus".to_string(),
        provider: crate::provider_keys::ProviderName::Anthropic,
        max_input_tokens: Some(500_000),
        max_output_tokens: Some(64_000),
        supports_thinking: None,
    }];
    let agent_model = resolve_agent_model(Some("claude-opus-4-8"), &cfg, "default-fallback");
    let eff = resolve_agent_context_config(&agent_model, &overrides, &discovered, &cfg.context);
    assert_eq!(eff.max_tokens, 500_000);
    assert_eq!(eff.compact_threshold, 400_000);
    assert_eq!(eff.compact_tail_tokens, cfg.context.compact_tail_tokens);
}

#[test]
fn tier_bindings_follow_live_slots_and_keep_tier_specific_effort() {
    let config = Config::default();
    let mut tiers = config.resolve_tiers().unwrap();
    tiers.cheap = "openai::shared-model".into();
    tiers.normal = tiers.cheap.clone();
    tiers.powerful = tiers.cheap.clone();
    tiers.default_model = tiers.normal.clone();
    tiers.default_tier = "normal".into();
    tiers.efforts.cheap = Some("low".into());
    tiers.efforts.normal = Some("medium".into());
    tiers.efforts.powerful = Some("high".into());
    for (binding, effort) in [("cheap", "low"), ("normal", "medium"), ("powerful", "high")] {
        let resolved = resolve_agent_model_binding(None, Some(binding), &config, &tiers);
        assert_eq!(resolved, "openai::shared-model");
        assert_eq!(
            resolve_agent_binding_reasoning_effort(
                None,
                None,
                Some(binding),
                &resolved,
                &tiers,
                &vec![]
            ),
            effort
        );
        assert_eq!(
            resolve_agent_binding_reasoning_effort(
                Some("off"),
                None,
                Some(binding),
                &resolved,
                &tiers,
                &vec![]
            ),
            "off"
        );
    }
    tiers.cheap = "openai::changed-model".into();
    assert_eq!(
        resolve_agent_model_binding(None, Some("cheap"), &config, &tiers),
        "openai::changed-model"
    );
    assert_eq!(
        resolve_agent_model_binding(Some("openai::pinned"), None, &config, &tiers),
        "openai::pinned"
    );
    assert_eq!(
        resolve_agent_model_binding(None, None, &config, &tiers),
        tiers.default_model
    );
}

#[test]
fn legacy_operator_tier_names_keep_adapter_and_account_routing() {
    let mut config = Config::default();
    config.models.insert(
        "cheap".into(),
        crate::config::ModelConfig {
            adapter: "openai".into(),
            model_name: "legacy-account-model".into(),
            endpoint: Some("https://operator.invalid/v1".into()),
            api_key_env: Some("LEGACY_ACCOUNT_KEY".into()),
            byok_provider: None,
        },
    );
    let tiers = config.resolve_tiers().unwrap();
    assert_eq!(
        resolve_agent_model_binding(Some("cheap"), None, &config, &tiers),
        "openai::legacy-account-model"
    );
    assert_eq!(
        resolve_agent_model_binding(None, Some("cheap"), &config, &tiers),
        tiers.cheap
    );
    let entry = config.merged_models().remove("cheap").unwrap();
    assert_eq!(entry.api_key_env.as_deref(), Some("LEGACY_ACCOUNT_KEY"));
    assert_eq!(
        entry.endpoint.as_deref(),
        Some("https://operator.invalid/v1")
    );
}

#[test]
fn resolve_agent_model_none_returns_tier_default() {
    let cfg = Config::default();
    let out = resolve_agent_model(None, &cfg, "claude-sonnet-4-6");
    assert_eq!(out, "claude-sonnet-4-6");
}

#[test]
fn resolve_agent_model_empty_string_returns_tier_default() {
    // Empty string is treated as "no override" — defensive against any
    // future caller that fails to coerce empty to NULL at the column level.
    let cfg = Config::default();
    let out = resolve_agent_model(Some(""), &cfg, "claude-haiku-4-5");
    assert_eq!(out, "claude-haiku-4-5");
}

#[test]
fn resolve_agent_model_namespaced_passes_through() {
    let cfg = Config::default();
    let out = resolve_agent_model(Some("openai::gpt-4o"), &cfg, "default");
    assert_eq!(out, "openai::gpt-4o");
}

#[test]
fn resolve_agent_reasoning_effort_rules() {
    let mut tiers = Config::default().resolve_tiers().unwrap();
    tiers.efforts.cheap = Some("low".into());
    tiers.efforts.powerful = Some("max".into());
    tiers.reasoning_effort = "high".into();
    let none = Vec::new();
    let resolve = |stored, model: Option<&str>| {
        let resolved = model.unwrap_or(&tiers.default_model).to_string();
        resolve_agent_reasoning_effort(stored, model, &resolved, &tiers, &none)
    };
    // Agent effort always wins, including an explicit off.
    assert_eq!(resolve(Some("off"), Some("claude-opus-4-8")), "off");
    // Unpinned agent: default tier's effort.
    assert_eq!(resolve(None, None), "high");
    assert_eq!(resolve(Some(""), Some("")), "high");
    // Tier model: that tier's effort.
    assert_eq!(resolve(None, Some(&tiers.cheap.clone())), "low");
    assert_eq!(resolve(None, Some(&tiers.powerful.clone())), "max");
    // Any other model: its middle level; non-adjustable → unset.
    assert_eq!(resolve(None, Some("claude-sonnet-5")), "medium");
    assert_eq!(resolve(None, Some("openai::gpt-4o")), "medium");
}

#[test]
fn canonicalize_uploads_dir_resolves_relative_to_absolute() {
    // Canonicalizes relative → absolute. Uses `migrations/` (always present) as
    // a stable existing path since `data/uploads` may not exist yet.
    let out = canonicalize_uploads_dir("migrations");
    assert!(
        std::path::Path::new(&out).is_absolute(),
        "relative path should canonicalize to absolute, got {out}"
    );
    assert!(out.ends_with("migrations"), "got {out}");
}

/// The WARN log is the only operator signal that the uploads dir didn't
/// resolve; lock the emit so a future refactor can't demote it to `debug!`
/// or drop it silently. This must stay the ONLY unit test reaching the
/// fallback `warn!` — add new Err-arm cases HERE, not as siblings: a
/// parallel subscriber-less hit poisons tracing's callsite-interest
/// cache and swallows the emit (CI flake).
#[test]
fn canonicalize_uploads_dir_falls_back_on_missing_path_and_warns() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
        type Writer = SharedBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(SharedBuf(buf.clone()))
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);

    // Nonexistent path falls back to as-configured (degraded, not catastrophic).
    let out = canonicalize_uploads_dir("/nonexistent/path/that/does/not/exist");

    drop(guard);
    assert_eq!(out, "/nonexistent/path/that/does/not/exist");
    let captured = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured.contains("WARN"),
        "WARN level should be emitted, got: {captured}"
    );
    assert!(
        captured.contains("uploads dir not canonicalizable"),
        "WARN message should name the canonicalize failure, got: {captured}"
    );
}

#[test]
fn canonicalize_uploads_dir_preserves_absolute_existing_path() {
    // Tempdir avoids host-specific symlinks (macOS routes /tmp → /private/tmp);
    // canonicalize the expected value too for a stable canonical-to-canonical compare.
    let tmp = tempfile::tempdir().expect("create tempdir");
    let expected = std::fs::canonicalize(tmp.path())
        .expect("canonicalize tempdir")
        .display()
        .to_string();
    let out = canonicalize_uploads_dir(tmp.path().to_str().expect("utf-8 path"));
    assert_eq!(out, expected);
}

async fn attach_http_tool(pool: &SqlitePool, agent_id: &str, name: &str, tool: &str) {
    let config = serde_json::json!({
        "url": "https://example.test/send",
        "method": "POST",
        "headers": {},
        "body_schema": {"type": "object"},
        "auth_kind": "none",
        "credential_status": "none",
        "tool_name": tool,
        "tool_description": "send",
    })
    .to_string();
    let integration = crate::db::create_integration(
        pool,
        "http",
        "http",
        name,
        &config,
        true,
        "self_only",
        "agent",
        agent_id,
    )
    .await
    .unwrap();
    crate::db::create_agent_integration(pool, agent_id, &integration.id)
        .await
        .unwrap();
}

async fn turn_tool_names(pool: SqlitePool, agent: &Agent) -> Vec<String> {
    let config = Arc::new(Config::default());
    let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .expect("tiers");
    let model_context = Arc::new(std::sync::RwLock::new(
        crate::config::ModelContextOverrides::new(),
    ));
    let deps = test_turn_deps(pool, config, model_context);
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    });
    let ctx = build_turn_context(&deps, agent, tiers, sandbox, None, None);
    let (tools, _, _, _) = ctx.build_tool_artifacts(agent).await;
    tools.iter().map(|t| t.name.to_string()).collect()
}

/// Forks own no `agent_integrations` rows; without the parent lookup a
/// scheduled fork would run with an empty integration tool surface.
#[tokio::test]
async fn ephemeral_fork_turn_offers_parent_integration_tools() {
    let pool = memory_pool().await;
    let parent =
        crate::db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
            .await
            .unwrap();
    attach_http_tool(&pool, &parent.id, "telegram", "telegram_send_message").await;
    let fork = crate::db::create_ephemeral_agent(
        &pool,
        &parent.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();

    let names = turn_tool_names(pool, &fork).await;
    assert!(
        names.iter().any(|n| n == "telegram_send_message"),
        "{names:?}"
    );
}

/// Duplicate tool names 400 the whole LLM call; the second is dropped.
#[tokio::test]
async fn turn_tool_catalog_drops_duplicate_integration_tool_names() {
    let pool = memory_pool().await;
    let agent = crate::db::create_agent(&pool, "dup", None, None, None, None, None, None, false)
        .await
        .unwrap();
    attach_http_tool(&pool, &agent.id, "first", "post_thing").await;
    attach_http_tool(&pool, &agent.id, "second", "post_thing").await;
    attach_http_tool(&pool, &agent.id, "shadow", "send_message").await;

    let names = turn_tool_names(pool, &agent).await;
    for tool in ["post_thing", "send_message"] {
        assert_eq!(
            names.iter().filter(|n| *n == tool).count(),
            1,
            "{tool}: {names:?}"
        );
    }
}
