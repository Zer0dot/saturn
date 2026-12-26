use super::*;
use crate::events::EventBus;

#[test]
fn attachment_errors_halt_with_the_actionable_local_message() {
    let detail = "Anthropic cannot read attachment 'archive.tar.gz'; convert it to PDF";
    let error = crate::executor::ExecutorError::Attachment(detail.to_string());
    assert_eq!(halt_message_for_error(&error).as_deref(), Some(detail));
}

#[test]
fn resolve_agent_model_cases() {
    let cfg = Config::default();
    for (stored, fallback, expected, why) in [
        (
            Some("kimi-k3"),
            "default-fallback",
            "openai::kimi-k3",
            "a built-in id resolves first, else genai routes it to Ollama",
        ),
        (None, "claude-sonnet-4-6", "claude-sonnet-4-6", "unset"),
        (Some(""), "claude-haiku-4-5", "claude-haiku-4-5", "empty"),
        (
            Some("openai::gpt-4o"),
            "default",
            "openai::gpt-4o",
            "namespaced",
        ),
    ] {
        assert_eq!(
            resolve_agent_model(stored, &cfg, fallback),
            expected,
            "{why}"
        );
    }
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
    let agent = serde_json::from_value(serde_json::json!({"id": id, "title": id,
        "status": AgentStatus::Idle, "last_activity": 0, "created_at": 0,
        "auto_terminate_after_callback": false, "is_skill_scout": false}))
    .unwrap();
    ReadyAgent {
        agent,
        user_priority,
    }
}

/// A user priority message dispatches even when every slot is taken; machine
/// urgency (agent sends, schedule fires) waits, or trigger fan-out swamps the
/// host. Bypassed agents never spend a capped slot.
#[test]
fn user_priority_bypasses_the_cap_and_others_fill_slots_in_order() {
    for (list, slots, expected) in [
        (vec![("u", true)], 0, vec!["u"]),
        (vec![("a", false)], 0, vec![]),
        (vec![("a", false), ("u", true)], 0, vec!["u"]),
        (
            vec![("a", false), ("b", false), ("c", false)],
            2,
            vec!["a", "b"],
        ),
        (
            vec![("a", false), ("u", true), ("b", false)],
            2,
            vec!["u", "a", "b"],
        ),
    ] {
        let ready_list = list.iter().map(|(id, up)| ready(id, *up)).collect();
        let ids: Vec<String> = select_dispatch_batch(ready_list, slots, |r| r.user_priority)
            .into_iter()
            .map(|r| r.agent.id)
            .collect();
        assert_eq!(ids, expected, "{list:?} with {slots} slots");
    }
}

#[tokio::test]
async fn held_expiry_cleanup_does_not_block_unrelated_ready_admission() {
    let pool = crate::test_support::pool().await;
    let victim = db::create_agent(
        &pool,
        db::NewAgent {
            idle_timeout_secs: Some(1),
            ..db::NewAgent::new("expired")
        },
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
    let (events, _) = EventBus::channel(16);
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
    let live = db::create_agent(
        &pool,
        db::NewAgent {
            idle_timeout_secs: Some(0),
            ..db::NewAgent::new("ready")
        },
    )
    .await
    .unwrap();
    db::create_message(
        &pool,
        db::NewMessage::new(&db::MessageSender::System, &live.id, "work"),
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

async fn turn_rig(pool: SqlitePool) -> (TurnDeps, ResolvedTiers, Arc<SandboxPolicy>) {
    let config = Arc::new(Config::default());
    let tiers = db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .expect("tiers");
    let provider_keys = Arc::new(std::sync::RwLock::new(
        crate::provider_keys::ProviderKeys::empty(),
    ));
    let models_overrides = Arc::new(std::sync::RwLock::new(
        crate::config::ModelOverridesMap::new(),
    ));
    let (events, _) = EventBus::channel(16);
    let deps = TurnDeps {
        uploads_dir: canonicalize_uploads_dir(&config.uploads.dir),
        pool: pool.clone(),
        config,
        events,
        protected_paths: Arc::new(ProtectedPaths::from_config(&[])),
        client: crate::config::build_client(models_overrides.clone(), provider_keys.clone()),
        interrupt_map: Default::default(),
        credential_key: Arc::new(crate::credentials::CredentialKey::from_secret(
            "test_cred_key_test_cred_key_test_cred_key_00000000",
        )),
        mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
        demos: Default::default(),
        watcher: crate::watcher::WatcherRuntime::new(),
        provider_keys,
        models_overrides,
        model_context: Default::default(),
        discovered_models: Default::default(),
        user_store: Default::default(),
        scout_tracker: crate::skills::scout::new_tracker(),
        sync_parked: crate::skills::sync_wait::new_parked(),
        github_token_cache: crate::github_app::GithubTokenCache::new(),
        work: Default::default(),
    };
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    });
    (deps, tiers, sandbox)
}

/// A turn rig over a fresh pool and an agent pinned to `model`.
async fn turn_fixture(model: &str) -> (TurnDeps, Agent, ResolvedTiers, Arc<SandboxPolicy>) {
    let pool = crate::test_support::pool().await;
    let agent = db::create_agent(
        &pool,
        db::NewAgent {
            model: Some(model),
            ..db::NewAgent::new("turn")
        },
    )
    .await
    .expect("create agent");
    let (deps, tiers, sandbox) = turn_rig(pool).await;
    (deps, agent, tiers, sandbox)
}

/// Only a fork whose asker just died waits for its termination.
#[tokio::test]
async fn orphaned_forks_rest_briefly() {
    let (deps, asker, ..) = turn_fixture("kimi-k2.6").await;
    let pool = &deps.pool;
    let sender = db::MessageSender::Agent(asker.id);
    for (auto_terminate, reason, age, orphaned) in [
        (true, Some("asker_terminated"), 0, true),
        (true, Some("asker_terminated"), ORPHAN_REST_SECS, false),
        (true, Some("stopped"), 0, false),
        (true, None, 0, false),
        (false, Some("asker_terminated"), 0, false),
    ] {
        let case = format!("{auto_terminate} {reason:?} {age}");
        let fork = db::NewAgent {
            auto_terminate_after_callback: auto_terminate,
            ..db::NewAgent::new(&case)
        };
        let mut fork = db::create_agent(pool, fork).await.unwrap();
        let ask = db::NewCallback::new(&sender, Some(&fork.id), 60);
        let ask = db::create_callback(pool, ask).await.unwrap().id;
        if let Some(reason) = reason {
            db::fail_callback(pool, &ask, reason).await.unwrap();
        }
        sqlx::query("UPDATE callbacks SET resolved_at = resolved_at - ? WHERE id = ?")
            .bind(age)
            .bind(&ask)
            .execute(pool)
            .await
            .unwrap();
        fork.spawn_callback_id = Some(ask);
        assert_eq!(is_orphaned(pool, &fork).await, orphaned, "{case}");
    }
}

/// `create_schedule` stores any future second an agent names.
#[tokio::test]
async fn a_schedule_at_the_end_of_time_leaves_the_maintenance_cadence_alone() {
    let (deps, agent, _, sandbox) = turn_fixture("kimi-k2.6").await;
    let never = db::NewAttachedIntegration {
        next_fire_at: Some(i64::MAX),
        ..db::NewAttachedIntegration::by_agent("schedule", "never", "{}", &agent.id)
    };
    db::create_attached_integration(&deps.pool, &never)
        .await
        .unwrap();
    let next = maintenance::Maintenance::new().tick(&deps, &sandbox).await;
    let poll = Duration::from_millis(deps.config.dispatcher.poll_interval_ms);
    assert_eq!(next, poll);
}

#[tokio::test]
async fn housekeeping_delivers_late_notices_and_sweeps_old_media() {
    let (deps, agent, _, sandbox) = turn_fixture("kimi-k2.6").await;
    let (pool, id) = (&deps.pool, &agent.id);
    let mut maintenance = maintenance::Maintenance::new();
    let turn = async |from, to| {
        let changed = db::transition_agent_status(pool, id, from, to).await;
        assert!(changed.unwrap());
    };
    turn(AgentStatus::Idle, AgentStatus::Executing).await;
    let kind = crate::prefix::NoticeKind::Identity;
    db::post_notice(pool, id, kind, "now B").await.unwrap();
    let tap = crate::test_support::tap(&deps.events, id).await;
    let store = async |age: i64| {
        sqlx::query("INSERT INTO media_blobs VALUES (?1, 'image/png', X'00', unixepoch() - ?1)")
            .bind(age)
            .execute(pool)
            .await
            .unwrap();
    };
    store(90_000).await;
    store(80_000).await;

    maintenance.tick(&deps, &sandbox).await;
    assert!(maintenance.media_swept().await);
    assert!(crate::test_support::queued(&tap).is_empty(), "a turn runs");
    turn(AgentStatus::Executing, AgentStatus::Idle).await;
    maintenance.tick(&deps, &sandbox).await;
    let live = crate::test_support::queued(&tap);
    let entry = serde_json::json!([{"Text": "now B"}]);
    assert!(matches!(&live[..], [event] if event["entry"]["content"] == entry));
    maintenance.tick(&deps, &sandbox).await;
    assert!(crate::test_support::queued(&tap).is_empty(), "told once");

    let left = async || -> Vec<String> {
        let left = sqlx::query_scalar("SELECT sha256 FROM media_blobs");
        left.fetch_all(pool).await.unwrap()
    };
    assert_eq!(left().await, ["80000"], "younger than a day");

    store(90_000).await;
    maintenance.tick(&deps, &sandbox).await;
    assert!(!maintenance.media_swept().await, "the next is a day away");
    assert_eq!(left().await.len(), 2);
}

/// A settings write through the shared `model_context` Arc must land in
/// the very next turn's `ExecutorContext.context_config` — reverting the
/// wiring to the global `config.context` fails here.
#[tokio::test]
async fn model_context_write_reaches_next_turn_executor_context() {
    let (deps, agent, tiers, sandbox) = turn_fixture("kimi-k2.6").await;

    let ctx = build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
    assert_eq!(*ctx.model, "openai::kimi-k2.6");
    assert_eq!(ctx.context_config, deps.config.context);
    assert_eq!(ctx.max_output_override, None);

    deps.model_context.write().unwrap().insert(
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
    let (deps, agent, tiers, sandbox) = turn_fixture("claude-opus-4-8").await;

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
    let (deps, agent, tiers, sandbox) = turn_fixture("anthropic::claude-test").await;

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
    let (deps, agent, tiers, sandbox) = turn_fixture("anthropic::claude-opus-5-5").await;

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
    let (deps, tiers, sandbox) = turn_rig(pool).await;
    let ctx = build_turn_context(&deps, agent, tiers, sandbox, None, None);
    let tools = ctx.render_tools(agent).await.unwrap();
    let names = tools.definitions().iter().map(|t| t.name.to_string());
    names.collect()
}

/// Forks own no `agent_integrations` rows; without the parent lookup a
/// scheduled fork would run with an empty integration tool surface.
#[tokio::test]
async fn ephemeral_fork_turn_offers_parent_integration_tools() {
    let pool = crate::test_support::pool().await;
    let parent = crate::test_support::agent(&pool, "parent").await;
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
    let pool = crate::test_support::pool().await;
    let agent = crate::test_support::agent(&pool, "dup").await;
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
