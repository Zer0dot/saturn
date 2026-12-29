use crate::common::{
    agent_row, create_test_agent, make_test_cookie, test_app_with_config_and_state, test_config,
    Api, TEST_OPERATOR_TOKEN,
};
use axum::http::StatusCode;
use saturn::config::{ModelConfig, WorkspaceConfig};
use serde_json::json;

fn anthropic(model_name: &str) -> ModelConfig {
    ModelConfig {
        adapter: "anthropic".into(),
        model_name: model_name.into(),
        endpoint: None,
        api_key_env: None,
        byok_provider: None,
    }
}

#[tokio::test]
async fn loadout_model_binding_saves_and_reloads_tiers_and_direct_models() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Loadout model binding", None).await;
    let path = format!("/api/v1/agents/{}", agent.id);
    for binding in ["claude-sonnet-4-6", "cheap", "normal", "powerful"] {
        let tier = matches!(binding, "cheap" | "normal" | "powerful");
        let (payload, field) = if tier {
            (json!({"model":null,"model_tier":binding}), "model_tier")
        } else {
            (json!({"model":binding,"model_tier":null}), "model")
        };
        let saved = api.put(&path, payload).await.ok();
        assert_eq!(saved[field], binding, "save {binding}");
        assert_eq!(api.get(&path).await.ok()[field], binding);
        assert_eq!(
            agent_row(&pool, &agent.id).await.model_tier.as_deref(),
            tier.then_some(binding)
        );
    }
}

#[tokio::test]
async fn create_preserves_tier_binding_and_update_still_rejects_typos() {
    let (api, pool) = Api::authed().await;
    for binding in ["cheap", "normal", "powerful"] {
        let body = json!({"title":format!("Tier {binding}"), "model_tier":binding});
        let agent = api
            .post("/api/v1/agents", body)
            .await
            .is(StatusCode::CREATED);
        assert_eq!(agent["model_tier"], binding);
        let id = agent["id"].as_str().unwrap();
        let path = format!("/api/v1/agents/{id}");
        let invalid = api.put(&path, json!({"model":"cheep"})).await;
        invalid.is(StatusCode::BAD_REQUEST);
        assert_eq!(
            agent_row(&pool, id).await.model_tier.as_deref(),
            Some(binding)
        );
        let cleared = api.put(&path, json!({"model":null})).await.ok();
        assert!(cleared["model"].is_null());
        assert!(cleared["model_tier"].is_null());
    }
}

#[tokio::test]
async fn explicit_tiers_and_legacy_operator_aliases_coexist_without_reinterpretation() {
    let mut config = test_config();
    for alias in ["cheap", "normal", "powerful"] {
        config
            .models
            .insert(alias.into(), anthropic("claude-sonnet-4-6"));
    }
    let (app, state) = test_app_with_config_and_state(config).await;
    let api = Api::login(&app, "tier_collision").await;
    let agent = create_test_agent(&state.pool, "Collision binding", None).await;
    let path = format!("/api/v1/agents/{}", agent.id);
    for alias in ["cheap", "normal", "powerful"] {
        for payload in [json!({"model_tier":alias}), json!({"model":alias})] {
            let tier = payload.get("model_tier").is_some();
            api.put(&path, payload).await.ok();
            let saved = agent_row(&state.pool, &agent.id).await;
            if tier {
                assert_eq!(saved.model_tier.as_deref(), Some(alias));
                assert!(saved.model.is_none());
            } else {
                assert_eq!(saved.model.as_deref(), Some(alias));
                assert!(saved.model_tier.is_none());
                let tiers = state.tiers.read().unwrap();
                assert_eq!(
                    saturn::dispatcher::resolve_agent_model_binding(
                        saved.model.as_deref(),
                        saved.model_tier.as_deref(),
                        &state.config,
                        &tiers
                    ),
                    state.config.resolve_model(alias)
                );
            }
        }
    }
    for invalid in [
        json!({"model_tier":"cheep"}),
        json!({"model":"cheap","model_tier":"normal"}),
    ] {
        api.put(&path, invalid).await.is(StatusCode::BAD_REQUEST);
    }
    let current = api
        .put(&path, json!({"system_prompt":"omit preserves binding"}))
        .await
        .ok();
    assert_eq!(current["model"], "powerful");
    assert!(current["model_tier"].is_null());
    let current = api.put(&path, json!({"model_tier":null})).await.ok();
    assert_eq!(current["model"], "powerful");
}

#[tokio::test]
async fn explicit_tier_survives_duplicate_ask_skill_and_continuation() {
    use saturn::db::{self, MessageSender};
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let pool = &state.pool;
    let target = db::create_agent(
        pool,
        db::NewAgent {
            model_tier: Some("powerful"),
            ..db::NewAgent::new("Tier host")
        },
    )
    .await
    .unwrap();
    let duplicate =
        db::duplicate_persistent_agent(pool, &Default::default(), &target, "Tier duplicate", None)
            .await
            .unwrap();
    let side_ask = db::create_initial_ask(
        pool,
        &target,
        &MessageSender::System,
        "Configuration only",
        &[],
        60,
        None,
    )
    .await
    .unwrap();
    let workspace = WorkspaceConfig {
        enabled: false,
        ..Default::default()
    };
    let (fork, _) = saturn::trigger_fork::spawn_ask_fork(
        pool,
        &state.events,
        &state.interrupt_map,
        &workspace,
        &target,
        saturn::trigger_fork::AskForkParams {
            asker: MessageSender::System,
            caller_label: "test".into(),
            guidance: "Test guidance",
            expected_wait_secs: 60,
            question: None,
            options: None,
            workstream: None,
            payload: "Configuration only",
            event_payload: None,
            snapshot_rowid: None,
        },
    )
    .await
    .map_err(|e| e.source)
    .unwrap();
    let continued =
        db::materialize_persistent_fork(pool, &Default::default(), &fork, "Tier continued")
            .await
            .unwrap();
    let root = tempfile::tempdir().unwrap();
    let (skill, _) = saturn::skills::run::spawn_skill_fork(
        pool,
        &state.events,
        saturn::skills::run::SkillForkParams {
            skill_name: "tier-config",
            rendered_body: "Configuration only",
            allowed_tools: &[],
            asker: MessageSender::System,
            caller_label: "test".into(),
            parent_agent_id: &target.id,
            snapshot: None,
            model: None,
            model_tier: target.model_tier.as_deref(),
            workstream: None,
            callback_ping_interval: 60,
            skills_dir: root.path().to_str().unwrap(),
            workspace_root: None,
            bash_user: None,
        },
    )
    .await
    .map_err(|e| e.message().to_owned())
    .unwrap();
    for agent in [duplicate, side_ask.fork, fork, continued, skill] {
        let saved = agent_row(pool, &agent.id).await;
        assert_eq!(agent.model_tier.as_deref(), Some("powerful"));
        assert_eq!(saved.model_tier, agent.model_tier);
        assert!(saved.model.is_none());
    }
}

#[tokio::test]
async fn tier_changes_clear_stale_errors_and_reject_old_terminal_outcomes() {
    use saturn::db;
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let api = Api::login(&app, "tier_stale").await;
    let agent = db::create_agent(
        &state.pool,
        db::NewAgent {
            model_tier: Some("cheap"),
            ..db::NewAgent::new("Tier reconnect")
        },
    )
    .await
    .unwrap();
    db::set_agent_errored(&state.pool, &agent.id, "no provider key set")
        .await
        .unwrap();
    let path = format!("/api/v1/agents/{}", agent.id);
    let saved = api.put(&path, json!({"model_tier":"powerful"})).await.ok();
    assert_eq!(saved["status"], "idle");
    let workspace = WorkspaceConfig {
        enabled: false,
        ..Default::default()
    };
    let error = saturn::executor::ExecutorError::MissingProviderKey {
        adapter: "synthetic".into(),
    };
    let stale = saturn::dispatcher::finalize_terminal_outcome_with_binding(
        &state.pool,
        &state.events,
        &workspace,
        &state.interrupt_map,
        &agent.id,
        None,
        Some("cheap"),
        false,
        &error,
    )
    .await;
    assert_eq!(
        stale, None,
        "tier identity matters even with equal concrete models"
    );
    assert_eq!(
        agent_row(&state.pool, &agent.id).await.status,
        db::AgentStatus::Idle
    );
}

/// Explicit opt-in: actual compiled production client against the real API router.
/// LOADOUT_TIER_UI_DIR points to a dx web/public bundle; NODE_PATH must provide
/// Playwright. Uses only synthetic identity/config and an in-memory database.
/// This is configuration-path proof, not managed-VM or provider-execution proof.
#[tokio::test]
#[ignore = "requires compiled production UI and Playwright; run explicitly with --ignored"]
async fn production_ui_tier_bindings() {
    let assets = std::path::PathBuf::from(std::env::var("LOADOUT_TIER_UI_DIR").unwrap())
        .canonicalize()
        .unwrap();
    assert!(assets.join("index.html").is_file());
    let mut config = test_config();
    config.workspace.enabled = false;
    let legacy_pin = anthropic("claude-opus-4-8");
    config
        .models
        .insert("@tier:cheap".into(), legacy_pin.clone());
    config.models.insert("cheap".into(), legacy_pin);
    let (app, state) = test_app_with_config_and_state(config).await;
    let pool = state.pool.clone();
    // Seed synthetic BYOK directly: never invoke the key endpoint's discovery task.
    let provider = saturn::provider_keys::ProviderName::Anthropic;
    saturn::db::upsert_system_provider_key(
        &pool,
        &state.credential_key,
        provider,
        "synthetic-loadout-key-not-real",
    )
    .await
    .unwrap();
    state
        .provider_keys
        .write()
        .unwrap()
        .set(provider, "synthetic-loadout-key-not-real".into());
    let cookie = make_test_cookie(&app, "synthetic_loadout_browser")
        .await
        .unwrap();
    let app = app.fallback(axum::routing::get(move |uri: axum::http::Uri| {
        let root = assets.clone();
        async move {
            let file = root.join(uri.path().trim_start_matches('/'));
            let file = match file.canonicalize() {
                Ok(file) if file.starts_with(&root) && file.is_file() => file,
                _ => root.join("index.html"),
            };
            let content_type = match file.extension().and_then(|s| s.to_str()) {
                Some("wasm") => "application/wasm",
                Some("js") => "text/javascript",
                Some("css") => "text/css",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                Some("woff2") => "font/woff2",
                _ => "text/html",
            };
            (
                [(axum::http::header::CONTENT_TYPE, content_type)],
                tokio::fs::read(file).await.unwrap(),
            )
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("harness/scripts/loadout-tier.cjs");
    let output = tokio::process::Command::new("node")
        .arg(script)
        .env("VIZ_URL", format!("http://{address}"))
        .env("LOADOUT_TIER_COOKIE", cookie)
        .env("LOADOUT_TIER_OPERATOR_TOKEN", TEST_OPERATOR_TOKEN)
        .kill_on_drop(true)
        .output()
        .await;
    server.abort();
    let _ = server.await;
    let output = output.unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let agents = saturn::db::list_agents(&pool, None, true).await.unwrap();
    assert_eq!(agents.len(), 1);
    assert!(agents[0].model.is_none());
    assert_eq!(agents[0].model_tier.as_deref(), Some("cheap"));
}

#[tokio::test]
async fn scout_overrides_patch_independently_and_reject_invalid_batches() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Scout overrides", None).await;
    let path = format!("/api/v1/agents/{}", agent.id);
    let mut expected = json!({});
    for patch in [
        json!({"skill_scout_model":"cheap", "skill_scout_reasoning_effort":"low"}),
        json!({"tool_scout_model":"normal", "tool_scout_reasoning_effort":"medium",
               "approval_scout_model":"claude-sonnet-4-6", "approval_scout_reasoning_effort":"high"}),
        json!({"skill_scout_model":"@chat", "tool_scout_model":"@chat", "approval_scout_model":"@chat"}),
        json!({"skill_scout_model":"cheap", "tool_scout_model":null, "approval_scout_reasoning_effort":null}),
        json!({"approval_scout_model":null, "tool_scout_reasoning_effort":null}),
    ] {
        let body = api.put(&path, patch.clone()).await.ok();
        expected
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(body.get(field), Some(value), "{field}");
        }
    }
    for field in [
        "tool_scout_model",
        "tool_scout_reasoning_effort",
        "approval_scout_model",
        "approval_scout_reasoning_effort",
    ] {
        let patch = json!({"skill_scout_model":null, (field):"invalid"});
        let status = api.put(&path, patch).await.status;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
    }
    let fresh = api.get(&path).await.ok();
    assert_eq!(fresh["skill_scout_model"], "cheap");
}
