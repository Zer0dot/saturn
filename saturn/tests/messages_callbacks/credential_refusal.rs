//! Declining a credential prompt resolves it as `User declined to answer.`
//! without storing a credential or activating the integration it belongs to.

use crate::common::{
    callback_row, create_test_agent, exec, exec_tool, test_app_with_config_and_state, test_config,
    Api, ToolResultExt,
};
use crate::support::{credential_ask, integration, user_id};
use axum::http::{Method, StatusCode};
use saturn::db::{self, CallbackStatus, CredentialPurpose, Integration, MessageType};
use serde_json::json;
use sqlx::SqlitePool;

const DECLINED: &str = "User declined to answer.";

async fn decline(api: &Api, agent: &str, callback: &str) -> StatusCode {
    let uri = format!("/api/v1/agents/{agent}/callbacks/{callback}/decline-credential");
    api.call(Method::POST, &uri, None).await.status
}

/// Answers through the priority route with the refusal's own wording.
async fn accept(api: &Api, agent: &str, callback: &str) -> StatusCode {
    let uri = format!("/api/v1/agents/{agent}/priority");
    let body = json!({"callback_id": callback, "payload": DECLINED});
    api.post(&uri, body).await.status
}

async fn saved(pool: &SqlitePool, id: &str) -> Integration {
    db::get_integration(pool, id).await.unwrap().unwrap()
}

async fn credential_named(pool: &SqlitePool, name: &str) -> Option<String> {
    db::get_credential_id_by_name(pool, name).await.unwrap()
}

async fn replies_to(pool: &SqlitePool, agent: &str, callback: &str) -> Vec<db::Message> {
    let inbox = db::get_agent_inbox(pool, agent, true).await.unwrap();
    inbox
        .into_iter()
        .filter(|msg| msg.callback_id.as_deref() == Some(callback))
        .collect()
}

#[tokio::test]
async fn credential_refusal_resolves_without_storing_or_activating() {
    let (api, pool) = Api::authed().await;
    let user = user_id(&pool, "test_user").await;
    let agent = create_test_agent(&pool, "Requester", None).await.id;
    for (kind, purpose, config) in [
        (
            "http",
            CredentialPurpose::Integration,
            json!({"credential_status": "pending_collection"}),
        ),
        (
            "mcp",
            CredentialPurpose::Mcp,
            json!({"status": "pending_credentials", "command": "/fixture/not-to-be-executed"}),
        ),
        (
            "watcher",
            CredentialPurpose::Watcher,
            json!({"poll_command":"true", "interval_seconds":60, "on_fire_message":"fixture", "timeout_seconds":1, "enabled":true, "credential_refs":[]}),
        ),
    ] {
        let integration = integration(&pool, kind, kind, &config, &agent).await;
        let ask = |question| {
            let purpose = Some(purpose.as_str());
            credential_ask(
                &pool,
                &agent,
                Some(&user),
                question,
                purpose,
                Some(&integration.id),
            )
        };
        let callback = ask("Provide `REFUSED_FIXTURE`").await;

        assert_eq!(
            decline(&api, &agent, &callback.id).await,
            StatusCode::CREATED,
            "{kind}"
        );
        assert_eq!(
            decline(&api, &agent, &callback.id).await,
            StatusCode::CONFLICT,
            "{kind}"
        );
        let resolved = callback_row(&pool, &callback.id).await;
        assert_eq!(resolved.status, CallbackStatus::Fulfilled, "{kind}");
        assert_eq!(
            resolved.response_payload.as_deref(),
            Some(DECLINED),
            "{kind}"
        );
        let replies = replies_to(&pool, &agent, &callback.id).await;
        assert_eq!(replies.len(), 1, "{kind}");
        assert_eq!(replies[0].msg_type, MessageType::CallbackResponse, "{kind}");
        assert_eq!(
            replies[0].payload,
            "Question:\n\nProvide `REFUSED_FIXTURE`\n\nAnswer: User declined to answer."
        );
        let untouched = saved(&pool, &integration.id).await;
        assert_eq!(untouched.config, config, "{kind}");
        assert!(untouched.credential_id.is_none(), "{kind}");
        assert!(untouched.next_fire_at.is_none(), "{kind}");
        if purpose == CredentialPurpose::Integration {
            let name = format!("integration:{}", integration.id);
            assert!(credential_named(&pool, &name).await.is_none());
            continue;
        }

        // Accepting another prompt for the same integration must not override refusal.
        let sibling = ask("Provide `SYNTHETIC_FIXTURE`").await;
        assert_eq!(accept(&api, &agent, &sibling.id).await, StatusCode::CREATED);
        let name = |env| format!("{kind}:{}:{env}", integration.id);
        assert!(credential_named(&pool, &name("REFUSED_FIXTURE"))
            .await
            .is_none());
        assert!(credential_named(&pool, &name("SYNTHETIC_FIXTURE"))
            .await
            .is_some());
        let after = saved(&pool, &integration.id).await;
        if purpose == CredentialPurpose::Mcp {
            assert_eq!(after.config["status"], "pending_credentials");
        } else {
            assert!(after.next_fire_at.is_none());
            let seeded = saturn::watcher::seed_if_credentials_ready(&pool, &integration.id)
                .await
                .unwrap();
            assert!(!seeded);
        }
    }
}

#[tokio::test]
async fn credential_refusal_requires_the_asking_agent_target_user_and_credential_kind() {
    let (api, pool) = Api::authed().await;
    let user = user_id(&pool, "test_user").await;
    let other = Api::login(&api.app, "other-refusal-user").await;
    let agent = create_test_agent(&pool, "Requester", None).await.id;
    let wrong = create_test_agent(&pool, "Wrong agent", None).await.id;
    for (purpose, wrong_kind_status) in [
        (Some("integration_credential"), StatusCode::CREATED),
        (None, StatusCode::BAD_REQUEST),
    ] {
        let callback =
            credential_ask(&pool, &agent, Some(&user), "Fixture prompt", purpose, None).await;
        assert_eq!(
            decline(&other, &agent, &callback.id).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            decline(&api, &wrong, &callback.id).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            callback_row(&pool, &callback.id).await.status,
            CallbackStatus::Pending
        );
        assert_eq!(decline(&api, &agent, &callback.id).await, wrong_kind_status);
    }
}

#[tokio::test]
async fn credential_refusal_blocks_reenabled_watcher_even_with_a_legacy_cursor() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Requester", None).await.id;
    let config = json!({"enabled": false, "poll_command": "true", "interval_seconds": 60,
        "on_fire_message": "unused", "timeout_seconds": 1, "credential_refs": []});
    let watcher = integration(&pool, "watcher", "Fixture watcher", &config, &agent).await;
    let purpose = Some("watcher_credential");
    let cb = credential_ask(
        &pool,
        &agent,
        None,
        "Provide `FIXTURE`",
        purpose,
        Some(&watcher.id),
    )
    .await;
    let enable = |enabled: bool| {
        let args = json!({ "integration_id": watcher.id, "enabled": enabled });
        exec_tool(&pool, &agent, "update_watcher", args)
    };

    enable(true).await.ok();
    let enabled = saved(&pool, &watcher.id).await;
    assert_eq!(enabled.config["enabled"], true);
    assert_eq!(enabled.next_fire_at, None);
    db::set_integration_next_fire_at(&pool, &watcher.id, 1)
        .await
        .unwrap();
    assert!(db::list_due_watchers(&pool, 1).await.unwrap().is_empty());

    assert_eq!(decline(&api, &agent, &cb.id).await, StatusCode::CREATED);
    for enabled in [false, true] {
        enable(enabled).await.ok();
    }
    assert_eq!(
        saved(&pool, &watcher.id).await.next_fire_at,
        Some(1),
        "refused watcher was not reseeded"
    );
    assert!(db::list_due_watchers(&pool, 1).await.unwrap().is_empty());
}

/// Both serial orders and both concurrent poll orders share one invariant.
#[tokio::test]
async fn credential_refusal_and_acceptance_obey_first_resolution_wins() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Requester", None).await.id;
    let config = json!({"credential_status": "pending_collection"});
    for (case, first) in [Some(true), Some(false), None, None]
        .into_iter()
        .enumerate()
    {
        let integration =
            integration(&pool, "http", &format!("Fixture {case}"), &config, &agent).await;
        let purpose = Some("integration_credential");
        let cb = credential_ask(
            &pool,
            &agent,
            None,
            "Synthetic value",
            purpose,
            Some(&integration.id),
        )
        .await;

        let submit = accept(&api, &agent, &cb.id);
        let refuse = decline(&api, &agent, &cb.id);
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
        let accept_won = accepted == StatusCode::CREATED;
        let expected_statuses = match accept_won {
            true => (StatusCode::CREATED, StatusCode::CONFLICT),
            false => (StatusCode::CONFLICT, StatusCode::CREATED),
        };
        assert_eq!((accepted, declined), expected_statuses, "case {case}");
        if let Some(first) = first {
            assert_eq!(accept_won, first, "case {case}");
        }

        let expected = match accept_won {
            true => CredentialPurpose::Integration.agent_history_hint(),
            false => DECLINED,
        };
        let resolved = callback_row(&pool, &cb.id).await;
        assert_eq!(resolved.status, CallbackStatus::Fulfilled);
        assert_eq!(resolved.response_payload.as_deref(), Some(expected));
        let stored = credential_named(&pool, &format!("integration:{}", integration.id)).await;
        assert_eq!(stored.is_some(), accept_won);
        let after = saved(&pool, &integration.id).await;
        assert_eq!(after.credential_id, stored);
        let status = if accept_won {
            "set"
        } else {
            "pending_collection"
        };
        assert_eq!(after.config["credential_status"], status);
        let replies = replies_to(&pool, &agent, &cb.id).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].msg_type, MessageType::CallbackResponse);
        assert!(replies[0].payload.ends_with(&format!("Answer: {expected}")));
    }
}

#[tokio::test]
async fn credential_refusal_never_activates_with_unpublished_or_failed_siblings() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let api = Api::login(&app, "credential-readiness-fixture").await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "Requester", None).await.id;
    for (kind, purpose, config) in [
        (
            "mcp",
            CredentialPurpose::Mcp,
            json!({
                "status":"pending_credentials", "command":"/fixture/not-to-be-executed",
                "env_var_names":["SYNTHETIC", "LATER"],
            }),
        ),
        (
            "watcher",
            CredentialPurpose::Watcher,
            json!({
                "enabled": true, "poll_command":"true", "interval_seconds":60,
                "on_fire_message":"unused", "timeout_seconds":1, "credential_refs":[],
                "credential_collection_count": 2,
            }),
        ),
    ] {
        let integration = integration(pool, kind, kind, &config, &agent).await;
        let ask = |question| {
            let purpose = Some(purpose.as_str());
            credential_ask(pool, &agent, None, question, purpose, Some(&integration.id))
        };
        let first = ask("Provide `SYNTHETIC`").await;
        assert_eq!(accept(&api, &agent, &first.id).await, StatusCode::CREATED);
        let after_first = saved(pool, &integration.id).await;
        if purpose == CredentialPurpose::Mcp {
            assert_eq!(after_first.config["status"], "pending_credentials");
        } else {
            assert!(after_first.next_fire_at.is_none());
        }

        let second = ask("Provide `LATER`").await;
        exec(
            pool,
            "CREATE TRIGGER fail_credential_insert BEFORE INSERT ON credentials
             BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END",
            &[],
        )
        .await;
        let status = accept(&api, &agent, &second.id).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{kind}");
        let failed = callback_row(pool, &second.id).await;
        assert_eq!(
            failed.status,
            CallbackStatus::Pending,
            "storage failure leaves the prompt actionable"
        );
        assert!(failed.response_payload.is_none());
        exec(pool, "DROP TRIGGER fail_credential_insert", &[]).await;
        assert_eq!(decline(&api, &agent, &second.id).await, StatusCode::CREATED);

        if purpose == CredentialPurpose::Mcp {
            saturn::mcp::replay_existing_integrations(
                pool.clone(),
                state.mcp.clone(),
                state.credential_key.clone(),
            )
            .await;
            let replayed = saved(pool, &integration.id).await;
            assert_eq!(replayed.config["status"], "pending_credentials");
        } else {
            let after = saved(pool, &integration.id).await;
            assert_eq!(after.config["credential_refs"].as_array().unwrap().len(), 1);
            assert!(after.next_fire_at.is_none());
            let seeded = saturn::watcher::seed_if_credentials_ready(pool, &integration.id)
                .await
                .unwrap();
            assert!(!seeded);
        }
    }
}

#[tokio::test]
async fn legacy_watcher_with_durable_credential_ref_remains_schedulable() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Requester", None).await.id;
    let config = json!({"enabled":true,"poll_command":"true","interval_seconds":60,"on_fire_message":"unused","credential_refs":[]});
    let watcher = integration(&pool, "watcher", "Legacy watcher", &config, &agent).await;
    let purpose = Some("watcher_credential");
    let callback = credential_ask(
        &pool,
        &agent,
        None,
        "Provide `FIXTURE`",
        purpose,
        Some(&watcher.id),
    )
    .await;

    assert_eq!(
        accept(&api, &agent, &callback.id).await,
        StatusCode::CREATED
    );
    db::set_callback_response_payload(&pool, &callback.id, DECLINED)
        .await
        .unwrap();

    let due = db::list_due_watchers(&pool, i64::MAX).await.unwrap();
    assert!(due.iter().any(|row| row.id == watcher.id));
}
