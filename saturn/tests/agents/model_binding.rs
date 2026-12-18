use crate::common::*;
use axum::http::{Method, StatusCode};
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn loadout_model_binding_saves_and_reloads_tiers_and_direct_models() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Loadout model binding", None).await;
    let path = format!("/api/v1/agents/{}", agent.id);
    for binding in ["claude-sonnet-4-6", "cheap", "normal", "powerful"] {
        let tier = matches!(binding, "cheap" | "normal" | "powerful");
        let payload = if tier {
            json!({"model":null,"model_tier":binding})
        } else {
            json!({"model":binding,"model_tier":null})
        };
        let response = app
            .clone()
            .oneshot(json_req(Method::PUT, &path, &cookie, &payload))
            .await
            .unwrap();
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "save {binding}: {body}");
        assert_eq!(body[if tier { "model_tier" } else { "model" }], binding);
        let fresh = app.clone().oneshot(get_req(&path, &cookie)).await.unwrap();
        assert_eq!(fresh.status(), StatusCode::OK);
        assert_eq!(
            body_json(fresh).await[if tier { "model_tier" } else { "model" }],
            binding
        );
        assert_eq!(
            saturn::db::get_agent(&pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .model_tier
                .as_deref(),
            tier.then_some(binding)
        );
    }
}

#[tokio::test]
async fn create_preserves_tier_binding_and_update_still_rejects_typos() {
    let (app, pool, cookie) = test_app_authed().await;
    for binding in ["cheap", "normal", "powerful"] {
        let response = app
            .clone()
            .oneshot(json_req(
                Method::POST,
                "/api/v1/agents",
                &cookie,
                &json!({"title":format!("Tier {binding}"), "model_tier":binding}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let agent = body_json(response).await;
        assert_eq!(agent["model_tier"], binding);
        let id = agent["id"].as_str().unwrap();
        let path = format!("/api/v1/agents/{id}");
        let invalid = app
            .clone()
            .oneshot(json_req(
                Method::PUT,
                &path,
                &cookie,
                &json!({"model":"cheep"}),
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            saturn::db::get_agent(&pool, id)
                .await
                .unwrap()
                .unwrap()
                .model_tier
                .as_deref(),
            Some(binding)
        );
        let cleared = app
            .clone()
            .oneshot(json_req(
                Method::PUT,
                &path,
                &cookie,
                &json!({"model":null}),
            ))
            .await
            .unwrap();
        assert_eq!(cleared.status(), StatusCode::OK);
        let cleared = body_json(cleared).await;
        assert!(cleared["model"].is_null());
        assert!(cleared["model_tier"].is_null());
    }
}

#[tokio::test]
async fn explicit_tiers_and_legacy_operator_aliases_coexist_without_reinterpretation() {
    let mut config = test_config();
    let original = saturn::config::ModelConfig {
        adapter: "anthropic".into(),
        model_name: "claude-sonnet-4-6".into(),
        endpoint: None,
        api_key_env: None,
        byok_provider: None,
    };
    for alias in ["cheap", "normal", "powerful"] {
        config.models.insert(alias.into(), original.clone());
    }
    let (app, state) = test_app_with_config_and_state(config).await;
    let cookie = make_test_cookie(&app, "tier_collision").await.unwrap();
    let agent = create_test_agent(&state.pool, "Collision binding", None).await;
    let path = format!("/api/v1/agents/{}", agent.id);
    for alias in ["cheap", "normal", "powerful"] {
        for payload in [json!({"model_tier":alias}), json!({"model":alias})] {
            let response = app
                .clone()
                .oneshot(json_req(Method::PUT, &path, &cookie, &payload))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let saved = saturn::db::get_agent(&state.pool, &agent.id)
                .await
                .unwrap()
                .unwrap();
            if payload.get("model_tier").is_some() {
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
        let response = app
            .clone()
            .oneshot(json_req(Method::PUT, &path, &cookie, &invalid))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &path,
            &cookie,
            &json!({"system_prompt":"omit preserves binding"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let current = body_json(response).await;
    assert_eq!(current["model"], "powerful");
    assert!(current["model_tier"].is_null());
    let response = app
        .oneshot(json_req(
            Method::PUT,
            &path,
            &cookie,
            &json!({"model_tier":null}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["model"], "powerful");
}

#[tokio::test]
async fn explicit_tier_survives_duplicate_ask_skill_and_continuation() {
    use saturn::db::{self, MessageSender};
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let pool = &state.pool;
    let target = db::create_agent_with_model_tier(
        pool,
        "Tier host",
        None,
        None,
        None,
        None,
        None,
        Some("powerful"),
        None,
        false,
    )
    .await
    .unwrap();
    let duplicate = db::duplicate_persistent_agent(pool, &target, "Tier duplicate", None)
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
    let workspace = saturn::config::WorkspaceConfig {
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
    let continued = db::materialize_persistent_fork(pool, &fork, "Tier continued")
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
        let saved = db::get_agent(pool, &agent.id).await.unwrap().unwrap();
        assert_eq!(agent.model_tier.as_deref(), Some("powerful"));
        assert_eq!(saved.model_tier, agent.model_tier);
        assert!(saved.model.is_none());
    }
}

#[tokio::test]
async fn tier_changes_clear_stale_errors_and_reject_old_terminal_outcomes() {
    use saturn::db;
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let cookie = make_test_cookie(&app, "tier_stale").await.unwrap();
    let agent = db::create_agent_with_model_tier(
        &state.pool,
        "Tier reconnect",
        None,
        None,
        None,
        None,
        None,
        Some("cheap"),
        None,
        false,
    )
    .await
    .unwrap();
    db::set_agent_errored(&state.pool, &agent.id, "no provider key set")
        .await
        .unwrap();
    let response = app
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &json!({"model_tier":"powerful"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = body_json(response).await;
    assert_eq!(saved["status"], "idle");
    let workspace = saturn::config::WorkspaceConfig {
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
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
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
    let legacy_pin = saturn::config::ModelConfig {
        adapter: "anthropic".into(),
        model_name: "claude-opus-4-8".into(),
        endpoint: None,
        api_key_env: None,
        byok_provider: None,
    };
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
    let (app, pool, cookie) = test_app_authed().await;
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
        let response = app
            .clone()
            .oneshot(json_req(Method::PUT, &path, &cookie, &patch))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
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
        let response = app
            .clone()
            .oneshot(json_req(Method::PUT, &path, &cookie, &patch))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
    }
    let fresh = body_json(app.oneshot(get_req(&path, &cookie)).await.unwrap()).await;
    assert_eq!(fresh["skill_scout_model"], "cheap");
}
