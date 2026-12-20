use crate::common::{
    create_test_agent, exec_tool, make_test_cookie, test_app_authed,
    test_app_with_config_and_state, test_config,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use saturn::db::{self, CallbackStatus, CredentialPurpose, MessageType};
use tower::ServiceExt;

async fn decline(app: &axum::Router, cookie: &str, agent: &str, callback: &str) -> Response {
    app.clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/agents/{agent}/callbacks/{callback}/decline-credential"
            ))
            .header("Cookie", cookie)
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap()
}

async fn accept(app: &axum::Router, cookie: &str, agent: &str, callback: &str) -> Response {
    app.clone()
        .oneshot(
            Request::post(format!("/api/v1/agents/{agent}/priority"))
                .header("Cookie", cookie)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({"callback_id": callback, "payload": "User declined to answer."})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn credential_refusal_resolves_without_storing_or_activating() {
    let (app, pool, cookie) = test_app_authed().await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let agent = create_test_agent(&pool, "Requester", None).await;
    for (kind, purpose, config) in [
        (
            "http",
            CredentialPurpose::Integration,
            serde_json::json!({"credential_status": "pending_collection"}),
        ),
        (
            "mcp",
            CredentialPurpose::Mcp,
            serde_json::json!({"status": "pending_credentials", "command": "/fixture/not-to-be-executed"}),
        ),
        (
            "watcher",
            CredentialPurpose::Watcher,
            serde_json::json!({"poll_command":"true", "interval_seconds":60, "on_fire_message":"fixture", "timeout_seconds":1, "enabled":true, "credential_refs":[]}),
        ),
    ] {
        let integration = db::create_integration(
            &pool,
            kind,
            kind,
            kind,
            &config.to_string(),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let ask = db::MessageSender::Agent(agent.id.clone());
        let callback = db::create_callback(
            &pool,
            db::NewCallback {
                target_user: Some(&user.id),
                question: Some("Provide `REFUSED_FIXTURE`"),
                purpose: Some(purpose.as_str()),
                purpose_ref: Some(&integration.id),
                ..db::NewCallback::new(&ask, None, 300)
            },
        )
        .await
        .unwrap();
        assert_eq!(
            decline(&app, &cookie, &agent.id, &callback.id)
                .await
                .status(),
            StatusCode::CREATED
        );
        assert_eq!(
            decline(&app, &cookie, &agent.id, &callback.id)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        let resolved = db::get_callback(&pool, &callback.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, CallbackStatus::Fulfilled);
        assert_eq!(
            resolved.response_payload.as_deref(),
            Some("User declined to answer.")
        );
        let messages = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
        let mut replies = messages
            .iter()
            .filter(|msg| msg.callback_id.as_deref() == Some(callback.id.as_str()));
        let reply = replies.next().unwrap();
        assert_eq!(reply.msg_type, MessageType::CallbackResponse);
        assert_eq!(
            reply.payload,
            "Question:\n\nProvide `REFUSED_FIXTURE`\n\nAnswer: User declined to answer."
        );
        assert!(replies.next().is_none());
        let saved = db::get_integration(&pool, &integration.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.config, config);
        assert!(saved.credential_id.is_none());
        assert!(saved.next_fire_at.is_none());
        if purpose == CredentialPurpose::Integration {
            assert!(db::get_credential_id_by_name(
                &pool,
                &format!("integration:{}", integration.id)
            )
            .await
            .unwrap()
            .is_none());
            continue;
        }

        // Accepting another prompt for the same integration must not override refusal.
        let sibling = db::create_callback(
            &pool,
            db::NewCallback {
                target_user: Some(&user.id),
                question: Some("Provide `SYNTHETIC_FIXTURE`"),
                purpose: Some(purpose.as_str()),
                purpose_ref: Some(&integration.id),
                ..db::NewCallback::new(&ask, None, 300)
            },
        )
        .await
        .unwrap();
        let answer = accept(&app, &cookie, &agent.id, &sibling.id).await;
        assert_eq!(answer.status(), StatusCode::CREATED);
        let name = |env| format!("{kind}:{}:{env}", integration.id);
        assert!(
            db::get_credential_id_by_name(&pool, &name("REFUSED_FIXTURE"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db::get_credential_id_by_name(&pool, &name("SYNTHETIC_FIXTURE"))
                .await
                .unwrap()
                .is_some()
        );
        let saved = db::get_integration(&pool, &integration.id)
            .await
            .unwrap()
            .unwrap();
        if purpose == CredentialPurpose::Mcp {
            assert_eq!(saved.config["status"], "pending_credentials");
        } else {
            assert!(saved.next_fire_at.is_none());
            assert!(
                !saturn::watcher::seed_if_credentials_ready(&pool, &integration.id)
                    .await
                    .unwrap()
            );
        }
    }
}

#[tokio::test]
async fn credential_refusal_requires_the_asking_agent_target_user_and_credential_kind() {
    let (app, pool, cookie) = test_app_authed().await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let other = make_test_cookie(&app, "other-refusal-user").await.unwrap();
    let agent = create_test_agent(&pool, "Requester", None).await;
    let wrong = create_test_agent(&pool, "Wrong agent", None).await;
    let ask = db::MessageSender::Agent(agent.id.clone());
    for (purpose, wrong_kind_status) in [
        (Some("integration_credential"), StatusCode::CREATED),
        (None, StatusCode::BAD_REQUEST),
    ] {
        let callback = db::create_callback(
            &pool,
            db::NewCallback {
                target_user: Some(&user.id),
                question: Some("Fixture prompt"),
                purpose,
                ..db::NewCallback::new(&ask, None, 300)
            },
        )
        .await
        .unwrap();
        assert_eq!(
            decline(&app, &other, &agent.id, &callback.id)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            decline(&app, &cookie, &wrong.id, &callback.id)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            db::get_callback(&pool, &callback.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            CallbackStatus::Pending
        );
        assert_eq!(
            decline(&app, &cookie, &agent.id, &callback.id)
                .await
                .status(),
            wrong_kind_status
        );
    }
}

#[tokio::test]
async fn credential_refusal_blocks_reenabled_watcher_even_with_a_legacy_cursor() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Requester", None).await;
    let watcher = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "Fixture watcher",
        &serde_json::json!({"enabled": false, "poll_command": "true", "interval_seconds": 60,
            "on_fire_message": "unused", "timeout_seconds": 1, "credential_refs": []})
        .to_string(),
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("Provide `FIXTURE`"),
            purpose: Some("watcher_credential"),
            purpose_ref: Some(&watcher.id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
        },
    )
    .await
    .unwrap();

    let enable = |enabled| {
        exec_tool(
            &pool,
            &agent.id,
            "update_watcher",
            serde_json::json!({
                "integration_id": watcher.id, "enabled": enabled,
            }),
        )
    };
    assert!(matches!(
        enable(true).await,
        saturn::tools::ToolResult::Success(_)
    ));
    let saved = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.config["enabled"], true);
    assert_eq!(saved.next_fire_at, None);

    db::set_integration_next_fire_at(&pool, &watcher.id, 1)
        .await
        .unwrap();
    assert!(db::list_due_watchers(&pool, 1).await.unwrap().is_empty());
    assert_eq!(
        decline(&app, &cookie, &agent.id, &cb.id).await.status(),
        StatusCode::CREATED
    );
    for enabled in [false, true] {
        assert!(matches!(
            enable(enabled).await,
            saturn::tools::ToolResult::Success(_)
        ));
    }
    let saved = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.next_fire_at,
        Some(1),
        "refused watcher was not reseeded"
    );
    assert!(db::list_due_watchers(&pool, 1).await.unwrap().is_empty());
}

#[tokio::test]
async fn credential_refusal_and_acceptance_obey_first_resolution_wins() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Requester", None).await;
    let asker = db::MessageSender::Agent(agent.id.clone());

    // Both serial orders and both concurrent poll orders share the same invariant.
    for (case, first) in [Some(true), Some(false), None, None]
        .into_iter()
        .enumerate()
    {
        let integration = db::create_integration(
            &pool,
            "http",
            "http",
            &format!("Fixture {case}"),
            r#"{"credential_status":"pending_collection"}"#,
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let cb = db::create_callback(
            &pool,
            db::NewCallback {
                question: Some("Synthetic value"),
                purpose: Some("integration_credential"),
                purpose_ref: Some(&integration.id),
                ..db::NewCallback::new(&asker, None, 300)
            },
        )
        .await
        .unwrap();
        let submit = accept(&app, &cookie, &agent.id, &cb.id);
        let refuse = decline(&app, &cookie, &agent.id, &cb.id);
        let (accepted, declined) = match first {
            Some(true) => (submit.await, refuse.await),
            Some(false) => {
                let refused = refuse.await;
                (submit.await, refused)
            }
            None if case == 2 => tokio::join!(submit, refuse),
            None => {
                let (refused, submitted) = tokio::join!(refuse, submit);
                (submitted, refused)
            }
        };
        let (winner, loser) = (accepted.status(), declined.status());
        let accept_won = winner == StatusCode::CREATED;
        assert_eq!(
            (winner, loser),
            if accept_won {
                (StatusCode::CREATED, StatusCode::CONFLICT)
            } else {
                (StatusCode::CONFLICT, StatusCode::CREATED)
            }
        );
        if let Some(first) = first {
            assert_eq!(accept_won, first);
        }

        let expected = if accept_won {
            CredentialPurpose::Integration.agent_history_hint()
        } else {
            "User declined to answer."
        };
        let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
        assert_eq!(resolved.status, CallbackStatus::Fulfilled);
        assert_eq!(resolved.response_payload.as_deref(), Some(expected));
        let stored =
            db::get_credential_id_by_name(&pool, &format!("integration:{}", integration.id))
                .await
                .unwrap();
        assert_eq!(stored.is_some(), accept_won);
        let saved = db::get_integration(&pool, &integration.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.credential_id, stored);
        assert_eq!(
            saved.config["credential_status"],
            if accept_won {
                "set"
            } else {
                "pending_collection"
            }
        );
        let messages = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
        let replies: Vec<_> = messages
            .iter()
            .filter(|msg| msg.callback_id.as_deref() == Some(cb.id.as_str()))
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].msg_type, MessageType::CallbackResponse);
        assert!(replies[0].payload.ends_with(&format!("Answer: {expected}")));
    }
}

#[tokio::test]
async fn credential_refusal_never_activates_with_unpublished_or_failed_siblings() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let pool = &state.pool;
    let cookie = make_test_cookie(&app, "credential-readiness-fixture")
        .await
        .unwrap();
    let agent = create_test_agent(pool, "Requester", None).await;
    let asker = db::MessageSender::Agent(agent.id.clone());
    for (kind, purpose, config) in [
        (
            "mcp",
            CredentialPurpose::Mcp,
            serde_json::json!({
                "status":"pending_credentials", "command":"/fixture/not-to-be-executed",
                "env_var_names":["SYNTHETIC", "LATER"],
            }),
        ),
        (
            "watcher",
            CredentialPurpose::Watcher,
            serde_json::json!({
                "enabled": true, "poll_command":"true", "interval_seconds":60,
                "on_fire_message":"unused", "timeout_seconds":1, "credential_refs":[],
                "credential_collection_count": 2,
            }),
        ),
    ] {
        let integration = db::create_integration(
            pool,
            kind,
            kind,
            kind,
            &config.to_string(),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let add = |question| {
            db::create_callback(
                pool,
                db::NewCallback {
                    question: Some(question),
                    purpose: Some(purpose.as_str()),
                    purpose_ref: Some(&integration.id),
                    ..db::NewCallback::new(&asker, None, 300)
                },
            )
        };
        let first = add("Provide `SYNTHETIC`").await.unwrap();
        assert_eq!(
            accept(&app, &cookie, &agent.id, &first.id).await.status(),
            StatusCode::CREATED
        );
        let saved = db::get_integration(pool, &integration.id)
            .await
            .unwrap()
            .unwrap();
        if purpose == CredentialPurpose::Mcp {
            assert_eq!(saved.config["status"], "pending_credentials");
        } else {
            assert!(saved.next_fire_at.is_none());
        }
        let second = add("Provide `LATER`").await.unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_credential_insert BEFORE INSERT ON credentials
            BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            accept(&app, &cookie, &agent.id, &second.id).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let failed = db::get_callback(pool, &second.id).await.unwrap().unwrap();
        assert_eq!(
            failed.status,
            CallbackStatus::Pending,
            "storage failure leaves the prompt actionable"
        );
        assert!(failed.response_payload.is_none());
        sqlx::query("DROP TRIGGER fail_credential_insert")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            decline(&app, &cookie, &agent.id, &second.id).await.status(),
            StatusCode::CREATED
        );
        if purpose == CredentialPurpose::Mcp {
            saturn::mcp::replay_existing_integrations(
                pool.clone(),
                state.mcp.clone(),
                state.credential_key.clone(),
            )
            .await;
            let saved = db::get_integration(pool, &integration.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.config["status"], "pending_credentials");
        } else {
            let saved = db::get_integration(pool, &integration.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.config["credential_refs"].as_array().unwrap().len(), 1);
            assert!(saved.next_fire_at.is_none());
            assert!(
                !saturn::watcher::seed_if_credentials_ready(pool, &integration.id)
                    .await
                    .unwrap()
            );
        }
    }
}

#[tokio::test]
async fn legacy_watcher_with_durable_credential_ref_remains_schedulable() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Requester", None).await;
    let watcher = db::create_integration(&pool, "watcher", "watcher", "Legacy watcher",
        r#"{"enabled":true,"poll_command":"true","interval_seconds":60,"on_fire_message":"unused","credential_refs":[]}"#,
        true, "self_only", "agent", &agent.id).await.unwrap();
    let callback = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("Provide `FIXTURE`"),
            purpose: Some("watcher_credential"),
            purpose_ref: Some(&watcher.id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
        },
    )
    .await
    .unwrap();
    assert_eq!(
        accept(&app, &cookie, &agent.id, &callback.id)
            .await
            .status(),
        StatusCode::CREATED
    );
    db::set_callback_response_payload(&pool, &callback.id, "User declined to answer.")
        .await
        .unwrap();
    assert!(db::list_due_watchers(&pool, i64::MAX)
        .await
        .unwrap()
        .iter()
        .any(|row| row.id == watcher.id));
}
