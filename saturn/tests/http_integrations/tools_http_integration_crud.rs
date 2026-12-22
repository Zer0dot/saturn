//! Primitives behind `list_http_integrations`, `update_http_integration` and
//! `delete_http_integration`: visibility, authorization, detach-or-delete and
//! the credential reap decision.

use saturn::db::{self, DetachOutcome};
use saturn::tools::delete_http_integration::{maybe_delete_credential, CredentialOutcome};
use saturn::tools::integration_auth::require_integration_owner_or_attached;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{allow_loopback, credential, exec_http, http_row, user};
use crate::common::{create_test_agent, create_test_message, test_pool, ToolResultExt};

/// `kind=http` row created by agent `creator` and attached to `attach`.
async fn seed(
    pool: &SqlitePool,
    creator: &str,
    attach: &[&str],
    title: &str,
    overrides: Value,
) -> String {
    let id = http_row(pool, ("agent", creator), title, overrides)
        .await
        .id;
    for agent in attach {
        db::create_agent_integration(pool, agent, &id)
            .await
            .unwrap();
    }
    id
}

#[tokio::test]
async fn list_returns_creator_owned_and_attached_http_integrations_only() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let alice_self = seed(&pool, &alice.id, &[&alice.id], "alice_self", json!({})).await;
    let bob_for_alice = seed(&pool, &bob.id, &[&alice.id], "bob_for_alice", json!({})).await;
    seed(&pool, &bob.id, &[&bob.id], "bob_self", json!({})).await;
    let config = json!({ "cron": "0 0 9 * * *", "message": "x", "enabled": true }).to_string();
    let new = db::NewAttachedIntegration::by_agent("schedule", "s", &config, &alice.id);
    db::create_attached_integration(&pool, &new).await.unwrap();

    let visible = db::list_integrations_of_kind_visible_to_agent(&pool, "http", &alice.id)
        .await
        .unwrap();
    let mut ids: Vec<String> = visible.into_iter().map(|i| i.id).collect();
    ids.sort();
    let mut expected = vec![alice_self, bob_for_alice];
    expected.sort();
    assert_eq!(
        ids, expected,
        "alice sees her own and bob's row for her, not bob's self row or her schedule"
    );
}

/// update_http_integration calls this helper when tool_name changes.
#[tokio::test]
async fn tool_name_collision_detected_by_validate_helper() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let config = json!({"tool_name": "existing_tool"});
    seed(&pool, &alice.id, &[&alice.id], "h", config).await;
    for (name, rejected, why) in [
        ("bash", true, "builtin tool name"),
        ("existing_tool", true, "existing per-agent tool_name"),
        ("h", false, "an existing title is not a tool_name"),
    ] {
        let res = saturn::tools::validate_http_integration_tool_name(&pool, &alice.id, name).await;
        assert_eq!(res.is_err(), rejected, "{why}: {name}");
    }
}

#[tokio::test]
async fn auth_allows_creator_and_attached_rejects_others_for_http() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let charlie = create_test_agent(&pool, "charlie", None).await;
    let id = seed(&pool, &alice.id, &[&bob.id], "h_tool", json!({})).await;
    let int = db::get_integration(&pool, &id).await.unwrap().unwrap();

    require_integration_owner_or_attached(&pool, &alice.id, &int)
        .await
        .expect("creator must be allowed");
    require_integration_owner_or_attached(&pool, &bob.id, &int)
        .await
        .expect("attached must be allowed");
    let err = require_integration_owner_or_attached(&pool, &charlie.id, &int)
        .await
        .expect_err("unrelated must be rejected");
    assert!(err.contains("not authorized"));
}

/// The caller detaches; the row goes once nobody else holds it, and an
/// unattached orphan is left for the creator's direct delete.
#[tokio::test]
async fn detach_or_delete_follows_remaining_attachments() {
    for (label, attached, expected, survivors) in [
        ("others attached", 2, DetachOutcome::Detached, &["bob"][..]),
        ("last attached", 1, DetachOutcome::DetachedAndDeleted, &[]),
        ("unattached orphan", 0, DetachOutcome::NotAttached, &[]),
    ] {
        let pool = test_pool().await;
        let alice = create_test_agent(&pool, "alice", None).await;
        let bob = create_test_agent(&pool, "bob", None).await;
        let agents = [alice.id.as_str(), bob.id.as_str()];
        let id = seed(&pool, &alice.id, &agents[..attached], "h_tool", json!({})).await;

        let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
            .await
            .unwrap();
        assert_eq!(outcome, expected, "{label}");
        if expected == DetachOutcome::NotAttached {
            assert!(db::delete_integration(&pool, &id).await.unwrap(), "{label}");
        }
        let row = db::get_integration(&pool, &id).await.unwrap();
        assert_eq!(
            row.is_some(),
            !survivors.is_empty(),
            "{label}: row kept iff shared"
        );
        let holders = db::get_agents_for_integration(&pool, &id).await.unwrap();
        let titles: Vec<String> = holders.into_iter().map(|a| a.title).collect();
        assert_eq!(titles, survivors, "{label}");
    }
}

/// Deleting an http row purges only `[trigger:http:<id>]` inbox messages.
#[tokio::test]
async fn http_trigger_purge_leaves_other_kinds_queued() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let id = seed(&pool, &alice.id, &[&alice.id], "h_tool", json!({})).await;
    let decoy = format!("[trigger:schedule:{id}]\nfire");
    create_test_message(&pool, &alice.id, &decoy).await;

    let purged = db::delete_pending_trigger_messages(&pool, "http", &id)
        .await
        .unwrap();
    assert_eq!(purged, 0, "a same-id trigger of another kind stays queued");
}

/// `maybe_delete_credential` after integration A is deleted: only an opted-in
/// delete of a credential no sibling references (by FK or lookup name) reaps.
#[tokio::test]
async fn delete_reaps_credential_only_when_flagged_and_orphaned() {
    let by_name = json!({ "auth_kind": "url_inline", "credential_lookup_name": "TEST_CRED" });
    for (label, flag, sibling, expected) in [
        ("flag off", false, None, CredentialOutcome::NotApplicable),
        ("orphan", true, None, CredentialOutcome::Deleted),
        (
            "sibling FK",
            true,
            Some((json!({ "auth_kind": "bearer" }), true)),
            CredentialOutcome::KeptStillReferenced,
        ),
        (
            "sibling lookup name",
            true,
            Some((by_name.clone(), false)),
            CredentialOutcome::KeptStillReferenced,
        ),
    ] {
        let pool = test_pool().await;
        let user_id = user(&pool, "alice-user").await;
        let alice = create_test_agent(&pool, "alice", None).await;
        let cred = credential(&pool, &user_id, "TEST_CRED", "x").await;
        let bearer = json!({ "auth_kind": "bearer" });
        let int_a = seed(&pool, &alice.id, &[&alice.id], "tool_a", bearer).await;
        db::set_integration_credential(&pool, &int_a, &cred)
            .await
            .unwrap();
        if let Some((config, by_fk)) = sibling {
            let int_b = seed(&pool, &alice.id, &[&alice.id], "tool_b", config).await;
            if by_fk {
                db::set_integration_credential(&pool, &int_b, &cred)
                    .await
                    .unwrap();
            }
        }
        db::delete_integration(&pool, &int_a).await.unwrap();

        let outcome = maybe_delete_credential(&pool, flag, Some(&cred), &int_a).await;
        assert_eq!(outcome, expected, "{label}");
        let kept = db::get_credential(&pool, &cred).await.unwrap().is_some();
        assert_eq!(kept, expected != CredentialOutcome::Deleted, "{label}");
    }

    let pool = test_pool().await;
    let outcome = maybe_delete_credential(&pool, true, None, "i1").await;
    assert_eq!(
        outcome,
        CredentialOutcome::NotApplicable,
        "no credential id"
    );
}

#[tokio::test]
async fn credential_is_referenced_covers_fk_and_name_lookup_branches() {
    let pool = test_pool().await;
    let user_id = user(&pool, "alice-user").await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let lonely = credential(&pool, &user_id, "LONELY", "x").await;
    let via_fk = credential(&pool, &user_id, "VIA_FK", "x").await;
    let via_name = credential(&pool, &user_id, "VIA_NAME", "x").await;
    let bearer = json!({ "auth_kind": "bearer" });
    let int_fk = seed(&pool, &alice.id, &[&alice.id], "fk_tool", bearer).await;
    db::set_integration_credential(&pool, &int_fk, &via_fk)
        .await
        .unwrap();
    let by_name = json!({ "auth_kind": "url_inline", "credential_lookup_name": "VIA_NAME" });
    seed(&pool, &alice.id, &[&alice.id], "name_tool", by_name).await;

    for (cred, excluding, expected, why) in [
        (&lonely, None, false, "referenced by nothing"),
        (&via_fk, None, true, "FK-referenced"),
        (&via_name, None, true, "name-lookup-referenced"),
        (
            &via_fk,
            Some(int_fk.as_str()),
            false,
            "only FK referrer excluded",
        ),
    ] {
        let referenced = db::credential_is_referenced(&pool, cred, excluding)
            .await
            .unwrap();
        assert_eq!(referenced, expected, "{why}");
    }
}

/// FK points to a real credential, lookup_name to a missing one: id-first
/// resolution sends the FK's token and never reaches the name lookup.
#[tokio::test]
async fn http_exec_resolves_fk_id_over_lookup_name() {
    allow_loopback();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api"))
        .and(header("authorization", "Bearer tokenA"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;
    let pool = test_pool().await;
    let user_id = user(&pool, "alice-user").await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let cred = credential(&pool, &user_id, "real-A", "tokenA").await;
    let config = json!({
        "url": format!("{}/api", mock.uri()),
        "auth_kind": "bearer",
        "credential_lookup_name": "nonexistent-name",
    });
    let id = seed(&pool, &alice.id, &[&alice.id], "h_tool", config).await;
    db::set_integration_credential(&pool, &id, &cred)
        .await
        .unwrap();
    let int = db::get_integration(&pool, &id).await.unwrap().unwrap();

    let v = exec_http(&pool, &int, json!({})).await.ok();
    assert_eq!(v["status"], 200, "the FK's token must authenticate: {v}");
}
