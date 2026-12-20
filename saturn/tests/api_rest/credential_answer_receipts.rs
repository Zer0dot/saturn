use crate::common;

use axum::http::{Method, StatusCode};
use common::*;
use http_body_util::BodyExt;
use saturn::{db, events::SystemEvent};
use tower::ServiceExt;

#[tokio::test]
async fn credential_answers_publish_only_receipts_but_encrypt_the_original() {
    for purpose in [
        db::CredentialPurpose::Integration,
        db::CredentialPurpose::Mcp,
        db::CredentialPurpose::Watcher,
    ] {
        let (app, state) = test_app_with_config_and_state(test_config()).await;
        let cookie = make_test_cookie(&app, "operator").await.unwrap();
        let agent = create_test_agent(&state.pool, "asker", None).await;
        let (kind, prefix, config) = match purpose {
            db::CredentialPurpose::Integration => (
                "http",
                "integration",
                serde_json::json!({"credential_status":"pending_collection"}),
            ),
            db::CredentialPurpose::Mcp => ("mcp", "mcp", serde_json::json!({})),
            db::CredentialPurpose::Watcher => (
                "watcher",
                "watcher",
                serde_json::json!({"poll_command":"true", "interval_seconds":60,
                    "on_fire_message":"ready", "timeout_seconds":60, "credential_refs":[]}),
            ),
        };
        let integration = db::create_integration(
            &state.pool,
            kind,
            kind,
            "test",
            &config.to_string(),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        if purpose == db::CredentialPurpose::Mcp {
            db::create_callback(
                &state.pool,
                db::NewCallback {
                    question: Some("Provide `OTHER`"),
                    purpose: Some(purpose.as_str()),
                    purpose_ref: Some(&integration.id),
                    ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
                },
            )
            .await
            .unwrap();
        }
        let callback = db::create_callback(
            &state.pool,
            db::NewCallback {
                question: Some("Provide `TOKEN`"),
                purpose: Some(purpose.as_str()),
                purpose_ref: Some(&integration.id),
                ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
            },
        )
        .await
        .unwrap();
        let mut events = state.events.subscribe();
        let mut sse = app
            .clone()
            .oneshot(get_req("/api/v1/events", &cookie))
            .await
            .unwrap()
            .into_body();
        let sentinel = "synthetic-secret-must-never-be-public-8y9z";
        let response = app
            .clone()
            .oneshot(json_req(
                Method::POST,
                &format!("/api/v1/agents/{}/inbox", agent.id),
                &cookie,
                &serde_json::json!({"payload":sentinel,"callback_id":callback.id}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let message = body_json(response).await;
        assert!(!message.to_string().contains(sentinel));
        assert!(message["payload"]
            .as_str()
            .unwrap()
            .contains(purpose.agent_history_hint()));

        let saved = db::get_callback(&state.pool, &callback.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.response_payload.as_deref(),
            Some(purpose.agent_history_hint())
        );
        let raw: String = sqlx::query_scalar("SELECT response_payload FROM callbacks WHERE id = ?")
            .bind(&callback.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert!(!raw.contains(sentinel));
        for uri in [
            format!("/api/v1/callbacks/{}", callback.id),
            format!("/api/v1/agents/{}/inbox", agent.id),
        ] {
            let response = app.clone().oneshot(get_req(&uri, &cookie)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!body_json(response).await.to_string().contains(sentinel));
        }
        let mut fulfilled = false;
        while let Ok(event) = events.try_recv() {
            assert!(!serde_json::to_string(&event).unwrap().contains(sentinel));
            if let SystemEvent::CallbackFulfilled { id, response, .. } = event {
                assert_eq!(id, callback.id);
                assert_eq!(response, purpose.agent_history_hint());
                fulfilled = true;
            }
        }
        assert!(fulfilled);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), sse.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        let wire = String::from_utf8(frame.to_vec()).unwrap();
        assert!(wire.contains("callback.fulfilled"));
        assert!(wire.contains(purpose.agent_history_hint()));
        assert!(!wire.contains(sentinel));
        let name = if purpose == db::CredentialPurpose::Integration {
            format!("{prefix}:{}", integration.id)
        } else {
            format!("{prefix}:{}:TOKEN", integration.id)
        };
        let credential_id = db::get_credential_id_by_name(&state.pool, &name)
            .await
            .unwrap()
            .unwrap();
        let credential = db::get_credential(&state.pool, &credential_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saturn::credentials::decrypt(&state.credential_key, &credential.encrypted_value)
                .unwrap(),
            sentinel
        );
    }
}

#[tokio::test]
async fn credential_receipts_cover_missing_question_and_batched_framing() {
    for batched in [false, true] {
        let (app, pool, cookie) = test_app_authed().await;
        let agent = create_test_agent(&pool, "asker", None).await;
        let subs = [db::SubQuestion {
            question: "Token?".into(),
            options: vec![],
        }];
        let callback = db::create_callback(
            &pool,
            db::NewCallback {
                sub_questions: batched.then_some(subs.as_slice()),
                purpose: Some("integration_credential"),
                ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
            },
        )
        .await
        .unwrap();
        let sentinel = "synthetic-secret-even-invalid-hooks-must-not-publish";
        let response = app
            .clone()
            .oneshot(json_req(
                Method::POST,
                &format!("/api/v1/agents/{}/inbox", agent.id),
                &cookie,
                &serde_json::json!({"payload":sentinel,"callback_id":callback.id}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let callback = db::get_callback(&pool, &callback.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            callback.response_payload.as_deref(),
            Some(db::CredentialPurpose::Integration.agent_history_hint())
        );
        assert!(!serde_json::to_string(&callback).unwrap().contains(sentinel));
    }
}

#[tokio::test]
async fn deleting_or_clearing_answered_unconsumed_requests_has_no_failure_cascade() {
    for clear in [false, true] {
        let (app, pool, event_tx) = test_app_with_events().await;
        let cookie = make_test_cookie(&app, "operator").await.unwrap();
        let asker = create_test_agent(&pool, "asker", None).await;
        let responder = create_test_agent(&pool, "responder", None).await;
        let (callback, message) = db::create_callback_request_message(
            &pool,
            &db::MessageSender::Agent(asker.id.clone()),
            &responder.id,
            60,
            None,
            db::Urgency::Normal,
            "question",
            None,
        )
        .await
        .unwrap();
        assert!(db::fulfill_callback(&pool, &callback.id).await.unwrap());
        db::set_callback_response_payload(&pool, &callback.id, "answer")
            .await
            .unwrap();
        let mut events = event_tx.subscribe();
        let (method, uri) = if clear {
            (
                Method::POST,
                format!("/api/v1/agents/{}/inbox/clear", responder.id),
            )
        } else {
            (
                Method::DELETE,
                format!("/api/v1/agents/{}/inbox/{}", responder.id, message.id),
            )
        };
        let response = app.oneshot(req(method, &uri, &cookie)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        if clear {
            assert_eq!(body["callbacks_failed"], 0);
            assert_eq!(body["auto_terminated_forks"], 0);
        }
        let saved = db::get_callback(&pool, &callback.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, db::CallbackStatus::Fulfilled);
        assert_eq!(saved.response_payload.as_deref(), Some("answer"));
        assert!(db::get_agent_inbox(&pool, &asker.id, true)
            .await
            .unwrap()
            .is_empty());
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(
                event,
                SystemEvent::CallbackFailed { .. }
                    | SystemEvent::UserCallbackFailed { .. }
                    | SystemEvent::AgentTerminated { .. }
            ));
        }
    }
}

#[tokio::test]
async fn failed_callback_update_does_not_publish_cascade_effects() {
    let (app, pool, event_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "operator").await.unwrap();
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let (callback, message) = db::create_callback_request_message(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        &responder.id,
        60,
        None,
        db::Urgency::Normal,
        "question",
        None,
    )
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_callback_failure BEFORE UPDATE OF status ON callbacks
        WHEN NEW.status = 'failed' BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut events = event_tx.subscribe();
    let response = app
        .oneshot(req(
            Method::DELETE,
            &format!("/api/v1/agents/{}/inbox/{}", responder.id, message.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        db::get_callback(&pool, &callback.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );
    assert!(db::get_agent_inbox(&pool, &asker.id, true)
        .await
        .unwrap()
        .is_empty());
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, SystemEvent::CallbackFailed { .. }));
    }
}

#[tokio::test]
async fn concurrent_fulfill_and_fail_have_exactly_one_terminal_winner() {
    for fail_first in [false, true] {
        let pool = test_pool().await;
        let asker = create_test_agent(&pool, "asker", None).await;
        let callback = create_test_callback(&pool, &asker.id, None, 60).await;
        let (fulfilled, failed) = if fail_first {
            let (failed, fulfilled) = tokio::join!(
                db::fail_callback(&pool, &callback.id, "message_deleted"),
                db::fulfill_callback(&pool, &callback.id)
            );
            (fulfilled.unwrap(), failed.unwrap())
        } else {
            let (fulfilled, failed) = tokio::join!(
                db::fulfill_callback(&pool, &callback.id),
                db::fail_callback(&pool, &callback.id, "message_deleted")
            );
            (fulfilled.unwrap(), failed.unwrap())
        };
        assert_ne!(fulfilled, failed);
        let saved = db::get_callback(&pool, &callback.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.status,
            if fulfilled {
                db::CallbackStatus::Fulfilled
            } else {
                db::CallbackStatus::Failed
            }
        );
        assert!(!db::fail_callback(&pool, &callback.id, "second failure")
            .await
            .unwrap());
        assert!(!db::fulfill_callback(&pool, &callback.id).await.unwrap());
    }
}
