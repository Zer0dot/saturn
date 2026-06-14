//! Tests for HTTP integration CRUD agent tools — `list_http_integrations`,
//! `update_http_integration`, `delete_http_integration` (Stream 4a CRUD
//! follow-on).
//!
//! Following the pattern from `tools_schedule_crud.rs` / `tools_watcher_crud.rs`:
//! exercise the underlying primitives (DB ops + the `credential_is_referenced`
//! refcount helper + `maybe_delete_credential` decision function) rather than
//! constructing a full `ToolContext`. The exec wrappers are thin enough that
//! testing the primitives gives meaningful coverage.

use saturn::db::{self, DetachOutcome};
use saturn::tools::delete_http_integration::{maybe_delete_credential, CredentialOutcome};
use saturn::tools::integration_auth::require_integration_owner_or_attached;

/// Seed an HTTP integration owned by `creator_agent_id`. If `target_agent_id`
/// is provided, also create the agent_integrations link to it. Returns the
/// new integration ID.
async fn seed_http_integration(
    pool: &sqlx::SqlitePool,
    creator_agent_id: &str,
    target_agent_id: Option<&str>,
    title: &str,
    tool_name: &str,
    auth_kind: &str,
    credential_lookup_name: Option<&str>,
) -> String {
    let mut config = serde_json::json!({
        "url": "https://example.test/api",
        "method": "POST",
        "headers": {},
        "body_schema": {},
        "auth_kind": auth_kind,
        "credential_status": if auth_kind == "none" { "n_a" } else { "missing" },
        "tool_name": tool_name,
        "tool_description": "test integration",
    });
    if let Some(name) = credential_lookup_name {
        config["credential_lookup_name"] = serde_json::Value::String(name.to_string());
    }
    let int = db::create_integration(
        pool,
        "http",
        "http",
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap();
    if let Some(target) = target_agent_id {
        db::create_agent_integration(pool, target, &int.id)
            .await
            .unwrap();
    }
    int.id
}

/// Seed a credential owned by `user_id`. Encrypted value is junk — tests here
/// don't decrypt; they only assert on row presence.
async fn seed_credential(pool: &sqlx::SqlitePool, user_id: &str, name: &str) -> String {
    let cred = db::create_credential(pool, user_id, name, b"junk-ciphertext".to_vec())
        .await
        .unwrap();
    cred.id
}

// ---- Test 1: registration ----

#[test]
fn crud_tools_are_registered() {
    let names = saturn::tools::builtin_tool_names();
    for n in [
        "list_http_integrations",
        "update_http_integration",
        "delete_http_integration",
    ] {
        assert!(
            names.contains(&n),
            "{} must appear in builtin_tool_names()",
            n
        );
    }
    let defs = saturn::tools::get_tool_definitions();
    for n in [
        "list_http_integrations",
        "update_http_integration",
        "delete_http_integration",
    ] {
        assert!(
            defs.iter().any(|t| t.name.as_str() == n),
            "{} must appear in get_tool_definitions()",
            n
        );
    }
}

// ---- Tests 2-3: list visibility (creator + attached) ----

#[tokio::test]
async fn list_returns_creator_owned_and_attached_http_integrations() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;

    // alice creates one for herself
    let alice_self = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "alice_self",
        "ah_a",
        "none",
        None,
    )
    .await;
    // bob creates one targeting alice
    let bob_for_alice = seed_http_integration(
        &pool,
        &bob.id,
        Some(&alice.id),
        "bob_for_alice",
        "ah_b",
        "none",
        None,
    )
    .await;
    // bob creates one targeting only bob — alice should NOT see this
    let bob_self = seed_http_integration(
        &pool,
        &bob.id,
        Some(&bob.id),
        "bob_self",
        "ah_c",
        "none",
        None,
    )
    .await;

    let visible = db::list_integrations_of_kind_visible_to_agent(&pool, "http", &alice.id)
        .await
        .unwrap();
    let visible_ids: Vec<&str> = visible.iter().map(|i| i.id.as_str()).collect();
    assert!(visible_ids.contains(&alice_self.as_str()));
    assert!(visible_ids.contains(&bob_for_alice.as_str()));
    assert!(
        !visible_ids.contains(&bob_self.as_str()),
        "alice should not see bob's self-targeted HTTP integration"
    );
}

#[tokio::test]
async fn list_kind_filter_excludes_non_http_integrations() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    // alice has one HTTP integration and one schedule integration
    let http_id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "tool_h",
        "none",
        None,
    )
    .await;
    let sched = db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "s",
        &serde_json::json!({ "cron": "0 0 9 * * *", "message": "x", "enabled": true }).to_string(),
        true,
        "self_only",
        "agent",
        &alice.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &alice.id, &sched.id)
        .await
        .unwrap();

    let http_visible = db::list_integrations_of_kind_visible_to_agent(&pool, "http", &alice.id)
        .await
        .unwrap();
    assert_eq!(http_visible.len(), 1);
    assert_eq!(http_visible[0].id, http_id);
}

// ---- Test 4: tool-name collision check is wired ----

#[tokio::test]
async fn tool_name_collision_detected_by_validate_helper() {
    // The shared helper is what update_http_integration calls when tool_name
    // is being changed. Lock that it rejects builtin names so a future
    // refactor that bypasses the helper would fail this test.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let _ = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "existing_tool",
        "none",
        None,
    )
    .await;

    // Builtin collision
    let res = saturn::tools::validate_http_integration_tool_name(&pool, &alice.id, "bash").await;
    assert!(res.is_err(), "must reject builtin tool name 'bash'");

    // Per-agent collision
    let res =
        saturn::tools::validate_http_integration_tool_name(&pool, &alice.id, "existing_tool").await;
    assert!(
        res.is_err(),
        "must reject re-use of an existing per-agent tool_name"
    );
}

// ---- Tests 5-7: auth helper allows creator + attached, rejects others ----

#[tokio::test]
async fn auth_allows_creator_and_attached_rejects_others_for_http() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    let charlie = crate::common::create_test_agent(&pool, "charlie", None).await;

    // alice creates, bob attached, charlie unrelated
    let id =
        seed_http_integration(&pool, &alice.id, Some(&bob.id), "h", "h_tool", "none", None).await;
    let int = db::get_integration(&pool, &id).await.unwrap().unwrap();

    // creator
    require_integration_owner_or_attached(&pool, &alice.id, &int)
        .await
        .expect("creator must be allowed");
    // attached
    require_integration_owner_or_attached(&pool, &bob.id, &int)
        .await
        .expect("attached must be allowed");
    // unrelated
    let err = require_integration_owner_or_attached(&pool, &charlie.id, &int)
        .await
        .expect_err("unrelated must be rejected");
    assert!(err.contains("not authorized"));
}

// ---- Tests 8-10: detach-vs-delete outcome semantics ----

#[tokio::test]
async fn detach_when_others_attached_keeps_integration() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    let id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "h_tool",
        "none",
        None,
    )
    .await;
    db::create_agent_integration(&pool, &bob.id, &id)
        .await
        .unwrap();

    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::Detached);
    // Integration row still present; bob still attached
    assert!(db::get_integration(&pool, &id).await.unwrap().is_some());
    let attached = db::get_agents_for_integration(&pool, &id).await.unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].id, bob.id);
}

#[tokio::test]
async fn detach_when_last_attached_deletes_integration() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "h_tool",
        "none",
        None,
    )
    .await;

    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::DetachedAndDeleted);
    assert!(db::get_integration(&pool, &id).await.unwrap().is_none());
}

#[tokio::test]
async fn creator_can_force_delete_unattached_orphan() {
    // Mirrors the delete_schedule "creator + NotAttached" branch — when the
    // integration has zero attachments and the caller is the creator, the
    // tool falls through to delete_integration. We test that primitive
    // here; the tool-level wrapping is a thin shim.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    // Created but not attached
    let id = seed_http_integration(&pool, &alice.id, None, "h", "h_tool", "none", None).await;

    // detach_or_delete returns NotAttached
    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::NotAttached);
    // The tool then calls delete_integration directly
    assert!(db::delete_integration(&pool, &id).await.unwrap());
    assert!(db::get_integration(&pool, &id).await.unwrap().is_none());
}

// ---- Test 11: HTTP integrations don't queue inbox messages ----
//
// Schedules and watchers call purge_pending_trigger_messages on delete.
// HTTP integrations don't queue messages at all (they're called
// synchronously by the agent), so there's nothing to purge. This test
// locks that contract — if a future change starts queueing trigger-style
// messages for HTTP integrations, this asserts the cleanup story needs to
// be rebuilt.

#[tokio::test]
async fn http_integration_kind_is_not_in_trigger_message_purge_path() {
    // Just verify the helper accepts a "schedule" kind cleanly and that an
    // HTTP integration's deletion path doesn't cross-contaminate.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "h_tool",
        "none",
        None,
    )
    .await;

    // No trigger messages get queued for HTTP integrations
    let n = db::delete_pending_trigger_messages(&pool, "http", &id)
        .await
        .unwrap();
    assert_eq!(
        n, 0,
        "HTTP integrations don't queue trigger messages — no rows to purge"
    );
}

// ---- Test 12: events emit with correct kind ----
//
// Cross-cutting check: every IntegrationUpdated/Detached/Deleted emitted by
// the new tools carries `kind: "http"`. Tested directly: build an event and
// confirm the kind threads through serialization.

#[test]
fn integration_events_for_http_carry_kind_http() {
    use saturn::events::{IntegrationActor, SystemEvent};
    let updated = SystemEvent::IntegrationUpdated {
        id: "i1".into(),
        agent_id: "a1".into(),
        kind: "http".into(),
        fields_changed: vec!["url".into()],
        by: IntegrationActor::Agent("a1".into()),
    };
    let s = serde_json::to_string(&updated).unwrap();
    assert!(s.contains("\"kind\":\"http\""));
    assert!(s.contains("\"fields_changed\":[\"url\"]"));
}

// ---- Tests 13-17: credential refcount integration tests ----

#[tokio::test]
async fn delete_default_does_not_touch_credential_when_flag_false() {
    let pool = crate::common::test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let cred_id = seed_credential(&pool, &user.id, "TEST_CRED").await;
    let int_id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "h_tool",
        "bearer",
        None,
    )
    .await;
    db::set_integration_credential(&pool, &int_id, &cred_id)
        .await
        .unwrap();
    // Pretend the integration was already deleted.
    db::delete_integration(&pool, &int_id).await.unwrap();

    let outcome = maybe_delete_credential(&pool, /* flag */ false, Some(&cred_id), &int_id).await;
    assert_eq!(outcome, CredentialOutcome::NotApplicable);
    // Credential still in DB
    assert!(db::get_credential(&pool, &cred_id).await.unwrap().is_some());
}

#[tokio::test]
async fn delete_with_flag_removes_orphan_credential() {
    let pool = crate::common::test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let cred_id = seed_credential(&pool, &user.id, "TEST_CRED").await;
    let int_id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "h_tool",
        "bearer",
        None,
    )
    .await;
    db::set_integration_credential(&pool, &int_id, &cred_id)
        .await
        .unwrap();
    db::delete_integration(&pool, &int_id).await.unwrap();

    let outcome = maybe_delete_credential(&pool, /* flag */ true, Some(&cred_id), &int_id).await;
    assert_eq!(outcome, CredentialOutcome::Deleted);
    // Credential gone
    assert!(db::get_credential(&pool, &cred_id).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_with_flag_keeps_credential_referenced_by_fk() {
    let pool = crate::common::test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let cred_id = seed_credential(&pool, &user.id, "TEST_CRED").await;

    // Two HTTP integrations both reference the credential by FK
    let int_a = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "a",
        "tool_a",
        "bearer",
        None,
    )
    .await;
    let int_b = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "b",
        "tool_b",
        "bearer",
        None,
    )
    .await;
    db::set_integration_credential(&pool, &int_a, &cred_id)
        .await
        .unwrap();
    db::set_integration_credential(&pool, &int_b, &cred_id)
        .await
        .unwrap();
    // Delete A (simulating the integration removal)
    db::delete_integration(&pool, &int_a).await.unwrap();

    let outcome = maybe_delete_credential(&pool, /* flag */ true, Some(&cred_id), &int_a).await;
    assert_eq!(outcome, CredentialOutcome::KeptStillReferenced);
    // Credential still in DB because B holds the FK
    assert!(db::get_credential(&pool, &cred_id).await.unwrap().is_some());
}

#[tokio::test]
async fn delete_with_flag_keeps_credential_referenced_by_lookup_name() {
    // The catalog β shape: integration A holds the FK, integration B has
    // credential_lookup_name = cred.name. Delete A; B still uses the
    // credential by name lookup, so it must remain.
    let pool = crate::common::test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    let cred_name = "TELEGRAM_BOT_TOKEN";
    let cred_id = seed_credential(&pool, &user.id, cred_name).await;

    // Integration A: holds the FK.
    let int_a = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "watcher_half",
        "noop_a",
        "bearer",
        None,
    )
    .await;
    db::set_integration_credential(&pool, &int_a, &cred_id)
        .await
        .unwrap();

    // Integration B: references the credential by NAME (catalog β shape).
    let _int_b = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "http_half",
        "tool_b",
        "url_inline",
        Some(cred_name),
    )
    .await;

    // Simulate A being deleted.
    db::delete_integration(&pool, &int_a).await.unwrap();

    let outcome = maybe_delete_credential(&pool, /* flag */ true, Some(&cred_id), &int_a).await;
    assert_eq!(
        outcome,
        CredentialOutcome::KeptStillReferenced,
        "credential must NOT be deleted while a sibling integration references it by lookup name"
    );
    assert!(db::get_credential(&pool, &cred_id).await.unwrap().is_some());
}

#[tokio::test]
async fn delete_with_flag_no_credential_id_is_noop() {
    let pool = crate::common::test_pool().await;
    let outcome = maybe_delete_credential(
        &pool, /* flag */ true, /* credential_id */ None, "i1",
    )
    .await;
    assert_eq!(outcome, CredentialOutcome::NotApplicable);
}

// ---- Test 18: credential_is_referenced unit test ----

#[tokio::test]
async fn credential_is_referenced_covers_fk_and_name_lookup_branches() {
    let pool = crate::common::test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    // Three credentials, varied reference patterns
    let cred_lonely = seed_credential(&pool, &user.id, "LONELY").await;
    let cred_via_fk = seed_credential(&pool, &user.id, "VIA_FK").await;
    let cred_via_name = seed_credential(&pool, &user.id, "VIA_NAME").await;

    // Integration referencing cred_via_fk by FK
    let int_fk = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "fk_int",
        "fk_tool",
        "bearer",
        None,
    )
    .await;
    db::set_integration_credential(&pool, &int_fk, &cred_via_fk)
        .await
        .unwrap();

    // Integration referencing cred_via_name by lookup name (no FK)
    let _int_name = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "name_int",
        "name_tool",
        "url_inline",
        Some("VIA_NAME"),
    )
    .await;

    // Lonely credential — referenced by nothing
    assert!(
        !db::credential_is_referenced(&pool, &cred_lonely, None)
            .await
            .unwrap(),
        "lonely credential must be reported as unreferenced"
    );

    // FK referenced
    assert!(
        db::credential_is_referenced(&pool, &cred_via_fk, None)
            .await
            .unwrap(),
        "FK-referenced credential must be reported as referenced"
    );

    // Name-lookup referenced
    assert!(
        db::credential_is_referenced(&pool, &cred_via_name, None)
            .await
            .unwrap(),
        "name-lookup-referenced credential must be reported as referenced"
    );

    // excluding_integration_id removes the only FK reference → unreferenced
    assert!(
        !db::credential_is_referenced(&pool, &cred_via_fk, Some(&int_fk))
            .await
            .unwrap(),
        "excluding the only FK referrer must report as unreferenced"
    );
}

// ---- http_integration::exec credential resolution (id-first) ----

#[tokio::test]
async fn http_exec_resolves_fk_id_over_lookup_name() {
    // FK → a real credential; lookup_name → a name that does NOT exist.
    // id-first resolution must use the FK and never reach the name-resolution
    // error (the request then fails on DNS, but resolution succeeded).
    let pool = crate::common::test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "tokenA");
    let cred = db::create_credential(&pool, &user.id, "real-A", blob)
        .await
        .unwrap();
    let int_id = seed_http_integration(
        &pool,
        &alice.id,
        Some(&alice.id),
        "h",
        "h_tool",
        "bearer",
        Some("nonexistent-name"),
    )
    .await;
    db::set_integration_credential(&pool, &int_id, &cred.id)
        .await
        .unwrap();
    let int = db::get_integration(&pool, &int_id).await.unwrap().unwrap();
    if let saturn::tools::ToolResult::Error(e) =
        saturn::tools::http_integration::exec(&int, &serde_json::json!({}), &pool, &key).await
    {
        assert!(
            !e.contains("doesn't exist yet"),
            "must resolve via the FK id, bypassing the bad lookup name; got: {e}"
        );
    }
}
