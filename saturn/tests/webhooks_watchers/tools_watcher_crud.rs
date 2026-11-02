//! Watcher CRUD tool tests: DB primitives + auth helper + registration
//! invariants (tool bodies are thin wrappers; runtime is covered elsewhere).

use saturn::api::integrations::WatcherConfig;
use saturn::db::{self, DetachOutcome};
use saturn::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};

/// Seed a watcher (creator = `created_by_id`), attach `target_agent`; return id.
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
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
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
    // Locks the watcher-specific cost model + arg-shape on THIS description
    // (cross-tool routing lives in the shared NORMS prefix, not asserted here).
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

    let alice_self = seed_watcher(&pool, &alice.id, &alice, "alice_tg", "true", 30).await;
    let bob_for_alice = seed_watcher(&pool, &bob.id, &alice, "bob_external", "true", 30).await;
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
    // Creator sees watchers targeting others too (mirrors schedule behavior).
    assert_eq!(
        alice_visible.len(),
        3,
        "alice should see all three: own + bob's-for-her + alice's-for-bob"
    );
}

#[tokio::test]
async fn list_watchers_visible_to_agent_filters_kind() {
    // A schedule attached to the same agent must not leak into kind='watcher'.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    seed_watcher(&pool, &alice.id, &alice, "real_watcher", "true", 30).await;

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
    // Locks the kind-agnostic auth helper (creator OR attached) for watchers.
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
    // detach_or_delete_integration must cascade-delete when caller is the
    // only attachment (kind=watcher).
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

    let after = db::get_integration(&pool, &id).await.unwrap();
    assert!(after.is_some());
    let agents = db::get_agents_for_integration(&pool, &id).await.unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].id, bob.id);
}

#[tokio::test]
async fn update_integration_preserves_kind_watcher_after_config_patch() {
    // A config patch clobbering `kind` would silently break list_due_watchers.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let id = seed_watcher(&pool, &alice.id, &alice, "w", "true", 30).await;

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
async fn update_watcher_persistent_toggle_round_trips_config() {
    // Mirrors update_watcher's exec write path: parse stored config, flip
    // `persistent`, update_integration, re-read.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let id = seed_watcher(&pool, &alice.id, &alice, "w", "true", 30).await;

    let integration = db::get_integration(&pool, &id).await.unwrap().unwrap();
    let mut cfg: WatcherConfig = serde_json::from_value(integration.config.clone()).unwrap();
    assert!(!cfg.persistent, "seed starts ephemeral");
    cfg.persistent = true;
    let new_config = serde_json::to_string(&cfg).unwrap();
    db::update_integration(&pool, &id, None, Some(&new_config), None)
        .await
        .unwrap();

    let post: WatcherConfig = serde_json::from_value(
        db::get_integration(&pool, &id)
            .await
            .unwrap()
            .unwrap()
            .config,
    )
    .unwrap();
    assert!(post.persistent, "persistent: true must round-trip");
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
    // Simulates handle_callback_response's write path: encrypt under
    // `watcher:<id>:<env_var>` and append to credential_refs.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let user = saturn::db::create_user(&pool, "alice-user").await.unwrap();
    let watcher_id = seed_watcher(&pool, &alice.id, &alice, "tg", "echo $TG_TOKEN", 0).await;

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

    let blob = saturn::db::get_encrypted_credential_by_name(&pool, &cred_name)
        .await
        .unwrap()
        .expect("credential must be stored");
    let recovered = saturn::credentials::decrypt(&cred_key, &blob).unwrap();
    assert_eq!(recovered, plaintext);
}

#[tokio::test]
async fn watchers_appear_in_get_integrations_for_agent() {
    // Watcher rows must surface in the generic per-agent integrations query too.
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
