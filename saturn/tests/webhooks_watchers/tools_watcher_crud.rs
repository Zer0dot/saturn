//! Tests for watcher CRUD agent tools — Phase 4 of the watcher stream.
//!
//! Same pattern as `tools_schedule_crud.rs`: exercise the underlying
//! primitives (DB ops + reused auth helper) plus the tool-registration
//! invariants. Building a full `ToolContext` is heavy and the tool-exec
//! bodies are thin wrappers — the runtime contract is already covered by
//! `tests/watcher_runtime.rs`.

use saturn::api::integrations::WatcherConfig;
use saturn::db::{self, DetachOutcome};
use saturn::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};

/// Seed a watcher integration and attach `target` to it. Returns the
/// integration ID. `creator_agent_id` becomes `created_by_id`.
async fn seed_watcher(
    pool: &sqlx::SqlitePool,
    creator_agent_id: &str,
    target_agent: &db::Agent,
    name: &str,
    poll_command: &str,
    interval_seconds: u32,
) -> String {
    let cfg = WatcherConfig {
        poll_command: poll_command.to_string(),
        interval_seconds,
        on_fire_message: "fired".into(),
        timeout_seconds: 60,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let config_str = serde_json::to_string(&cfg).unwrap();
    let int = db::create_integration(
        pool,
        "watcher",
        "watcher",
        name,
        &config_str,
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap();
    db::create_agent_integration(pool, &target_agent.id, &int.id)
        .await
        .unwrap();
    int.id
}

#[test]
fn watcher_crud_tools_are_registered() {
    let names = saturn::tools::builtin_tool_names();
    for n in [
        "create_watcher",
        "list_watchers",
        "update_watcher",
        "delete_watcher",
    ] {
        assert!(
            names.contains(&n),
            "{} must appear in builtin_tool_names()",
            n
        );
    }
    let defs = saturn::tools::get_tool_definitions();
    for n in [
        "create_watcher",
        "list_watchers",
        "update_watcher",
        "delete_watcher",
    ] {
        assert!(
            defs.iter().any(|t| t.name.as_str() == n),
            "{} must appear in get_tool_definitions()",
            n
        );
    }
}

#[test]
fn create_watcher_description_carries_load_bearing_phrases() {
    // Phrases that must live on this tool's description specifically (vs
    // the NORMS prefix, which carries the cross-tool discriminators —
    // schedule-vs-watcher-vs-webhook routing — and the global credential
    // security claim "agent never sees the value"). What's locked here is
    // the watcher-specific cost model + arg-shape, which would be lost if
    // the description got hollowed out by a future trim pass.
    let defs = saturn::tools::get_tool_definitions();
    let create = defs
        .iter()
        .find(|t| t.name.as_str() == "create_watcher")
        .expect("create_watcher must be registered");
    let desc = create.description.as_deref().unwrap_or_default();

    for phrase in [
        "interval_seconds = 0",       // continuous mode is the headline
        "no fire = no LLM cost",      // idle-cost claim
        "long-poll",                  // chat-style trigger model
        "env_credentials_to_collect", // collect-credentials field name
        "env_credentials_to_reuse",   // reuse-credentials field name
    ] {
        assert!(
            desc.contains(phrase),
            "create_watcher description must contain {:?}; got: {}",
            phrase,
            desc
        );
    }
}

#[tokio::test]
async fn list_watchers_visible_to_agent_returns_creator_and_target() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;

    // alice creates a watcher targeting herself
    let alice_self = seed_watcher(&pool, &alice.id, &alice, "alice_tg", "true", 30).await;
    // bob creates a watcher targeting alice
    let bob_for_alice = seed_watcher(&pool, &bob.id, &alice, "bob_external", "true", 30).await;
    // alice creates a watcher for bob (alice should NOT see this — she's
    // neither creator-target nor attached)
    let _alice_for_bob = seed_watcher(&pool, &alice.id, &bob, "alice_for_bob", "true", 30).await;

    let alice_visible = db::list_integrations_of_kind_visible_to_agent(&pool, "watcher", &alice.id)
        .await
        .unwrap();
    let ids: Vec<&String> = alice_visible.iter().map(|i| &i.id).collect();
    assert!(
        ids.contains(&&alice_self),
        "alice must see her own self-targeted watcher"
    );
    assert!(
        ids.contains(&&bob_for_alice),
        "alice must see bob's watcher targeting her"
    );
    // The watcher alice created targeting bob: alice IS the creator, so
    // it appears in her view too. (Mirrors schedule behavior.)
    assert_eq!(
        alice_visible.len(),
        3,
        "alice should see all three: own + bob's-for-her + alice's-for-bob"
    );
}

#[tokio::test]
async fn list_watchers_visible_to_agent_filters_kind() {
    // Make sure the SQL filter `kind = 'watcher'` is honored — a schedule
    // attached to the same agent must not appear in list_watchers output.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    seed_watcher(&pool, &alice.id, &alice, "real_watcher", "true", 30).await;

    // Seed a schedule too — should NOT appear.
    let schedule_cfg = serde_json::json!({
        "kind": "schedule",
        "cron": "0 0 9 * * *",
        "message": "morning",
        "enabled": true,
    })
    .to_string();
    let schedule_int = db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "noisy_schedule",
        &schedule_cfg,
        true,
        "self_only",
        "agent",
        &alice.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &alice.id, &schedule_int.id)
        .await
        .unwrap();

    let visible = db::list_integrations_of_kind_visible_to_agent(&pool, "watcher", &alice.id)
        .await
        .unwrap();
    assert_eq!(
        visible.len(),
        1,
        "schedule must not leak into list_watchers"
    );
    assert_eq!(visible[0].kind, "watcher");
}

#[tokio::test]
async fn require_integration_owner_or_attached_reused_for_watcher_creator() {
    // The watcher tools reuse `require_integration_owner_or_attached`
    // (kind-agnostic — checks creator OR currently-attached). Lock that
    // the creator path works for kind=watcher rows.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;

    let id = seed_watcher(&pool, &alice.id, &bob, "by_alice", "true", 30).await;
    let integration = db::get_integration(&pool, &id).await.unwrap().unwrap();

    // alice = creator, not attached → allowed
    require_integration_owner_or_attached(&pool, &alice.id, &integration)
        .await
        .expect("creator must pass auth");
    // bob = attached, not creator → allowed
    require_integration_owner_or_attached(&pool, &bob.id, &integration)
        .await
        .expect("attached agent must pass auth");
    // an unrelated agent → denied
    let charlie = crate::common::create_test_agent(&pool, "charlie", None).await;
    let denied = require_integration_owner_or_attached(&pool, &charlie.id, &integration).await;
    assert!(denied.is_err(), "unrelated agent must be denied");
}

#[tokio::test]
async fn delete_watcher_path_detaches_and_deletes_when_last_attached() {
    // The delete_watcher tool delegates to db::detach_or_delete_integration.
    // Lock that the cascade path works for kind=watcher (DetachedAndDeleted
    // when the caller is the only attachment).
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    let id = seed_watcher(&pool, &alice.id, &alice, "solo", "true", 30).await;

    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::DetachedAndDeleted);

    let after = db::get_integration(&pool, &id).await.unwrap();
    assert!(
        after.is_none(),
        "watcher row must be gone after last detach"
    );
}

#[tokio::test]
async fn delete_watcher_path_only_detaches_when_others_remain() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;

    let id = seed_watcher(&pool, &alice.id, &alice, "shared", "true", 30).await;
    db::create_agent_integration(&pool, &bob.id, &id)
        .await
        .unwrap();

    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::Detached);

    // Row still exists; bob still attached.
    let after = db::get_integration(&pool, &id).await.unwrap();
    assert!(after.is_some());
    let agents = db::get_agents_for_integration(&pool, &id).await.unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].id, bob.id);
}

#[tokio::test]
async fn update_integration_preserves_kind_watcher_after_config_patch() {
    // Smoke-test that updating a watcher's config via the same db op the
    // update_watcher tool calls doesn't accidentally clobber the row's
    // kind column. (Regression guard: a careless UPDATE that touched kind
    // would silently break list_due_watchers' filter.)
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let id = seed_watcher(&pool, &alice.id, &alice, "w", "true", 30).await;

    // Apply a config patch — flip enabled to false.
    let mut integration = db::get_integration(&pool, &id).await.unwrap().unwrap();
    let mut cfg: WatcherConfig = serde_json::from_value(integration.config.clone()).unwrap();
    cfg.enabled = false;
    let new_config = serde_json::to_string(&cfg).unwrap();

    db::update_integration(&pool, &id, None, Some(&new_config), None)
        .await
        .unwrap();

    integration = db::get_integration(&pool, &id).await.unwrap().unwrap();
    assert_eq!(integration.kind, "watcher", "kind must survive update");
    let post: WatcherConfig = serde_json::from_value(integration.config.clone()).unwrap();
    assert!(!post.enabled);
}

#[tokio::test]
async fn integration_target_for_event_picks_caller_when_attached() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let id = seed_watcher(&pool, &alice.id, &alice, "w", "true", 30).await;

    let integration = db::get_integration(&pool, &id).await.unwrap().unwrap();
    let event_target = integration_target_for_event(&pool, &alice.id, &integration).await;
    assert_eq!(event_target, alice.id);
}

#[tokio::test]
async fn create_watcher_handle_callback_response_appends_credential_ref() {
    // Phase 4.5 contract: when a `watcher_credential` callback is
    // answered, the answer should be encrypted under
    // `watcher:<id>:<env_var>` and the watcher's `credential_refs`
    // should grow to include a reference to the new credential.
    //
    // We exercise this end-to-end by simulating what
    // `handle_callback_response` does (encrypt + store + json_set on
    // config) and asserting the resulting WatcherConfig.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let user = saturn::db::create_user(&pool, "alice").await.unwrap();
    let watcher_id = seed_watcher(&pool, &alice.id, &alice, "tg", "echo $TG_TOKEN", 0).await;

    // Mimic the new arm of handle_callback_response.
    let cred_key = crate::common::test_credential_key();
    let env_var = "TG_TOKEN";
    let plaintext = "secret-bot-token";
    let encrypted = saturn::credentials::encrypt(&cred_key, plaintext);
    let cred_name = format!("watcher:{}:{}", watcher_id, env_var);
    let cred = saturn::db::create_credential(&pool, &user.id, &cred_name, encrypted)
        .await
        .unwrap();

    let new_ref = serde_json::json!({
        "name": env_var,
        "source_credential_id": cred.id,
        "source_credential_name": cred_name,
    });
    sqlx::query(
        "UPDATE integrations \
         SET config = json_set(config, '$.credential_refs', \
             json_insert(COALESCE(json_extract(config, '$.credential_refs'), json('[]')), \
                         '$[#]', json(?))), \
             updated_at = ? \
         WHERE id = ?",
    )
    .bind(new_ref.to_string())
    .bind(chrono::Utc::now().timestamp())
    .bind(&watcher_id)
    .execute(&pool)
    .await
    .unwrap();

    // Verify the watcher's config picked up the ref.
    let integration = saturn::db::get_integration(&pool, &watcher_id)
        .await
        .unwrap()
        .unwrap();
    let cfg: WatcherConfig = serde_json::from_value(integration.config).unwrap();
    assert_eq!(cfg.credential_refs.len(), 1);
    assert_eq!(cfg.credential_refs[0].name, env_var);
    assert_eq!(cfg.credential_refs[0].source_credential_name, cred_name);
    assert_eq!(
        cfg.credential_refs[0].source_credential_id,
        Some(cred.id.clone()),
        "the appended ref must carry the stable credential id (forward id-linkage)"
    );

    // And the credentials table holds the encrypted blob.
    let blob = saturn::db::get_encrypted_credential_by_name(&pool, &cred_name)
        .await
        .unwrap()
        .expect("credential must be stored");
    let recovered = saturn::credentials::decrypt(&cred_key, &blob).unwrap();
    assert_eq!(recovered, plaintext);
}

#[tokio::test]
async fn watchers_appear_in_get_integrations_for_agent() {
    // Phase 2 unit tests cover derive_status; this is the round-trip
    // through the generic per-agent integrations query that the visualizer
    // uses to populate the right-side panel. Locks that watcher rows
    // surface alongside http/mcp/schedule/webhook attachments.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    seed_watcher(&pool, &alice.id, &alice, "vis_test", "true", 30).await;

    let attached = db::get_integrations_for_agent(&pool, &alice.id)
        .await
        .unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].kind, "watcher");
    assert_eq!(attached[0].title, "vis_test");
}
