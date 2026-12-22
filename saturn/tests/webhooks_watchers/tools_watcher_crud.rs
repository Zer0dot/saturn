//! Watcher CRUD tool tests: registration, DB primitives and the auth helper
//! (tool bodies are thin wrappers; the runtime is covered elsewhere).

use crate::common::{create_test_agent, test_pool};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db::{self, DetachOutcome};
use saturn::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};
use serde_json::json;
use sqlx::SqlitePool;

async fn seed(pool: &SqlitePool, creator: &str, target: &str, title: &str) -> String {
    let cfg = watcher_cfg("true");
    seed_integration(pool, "watcher", title, &cfg, creator, &[target])
        .await
        .id
}

/// Each tool is registered, and its description carries the phrases agents
/// rely on (any one phrase of a group suffices); listed schema properties exist.
#[test]
fn watcher_webhook_and_mcp_tools_register_with_load_bearing_docs() {
    let names = saturn::tools::builtin_tool_names();
    let defs = saturn::tools::get_tool_definitions();
    // (tool, description phrase groups, schema properties)
    type Contract = (
        &'static str,
        &'static [&'static [&'static str]],
        &'static [&'static str],
    );
    let tools: [Contract; 6] = [
        (
            "create_watcher",
            &[
                &["interval_seconds = 0"],
                &["no fire = no LLM cost"],
                &["long-poll"],
                &["env_credentials_to_collect"],
                &["env_credentials_to_reuse"],
                &["ephemeral"],
                &["persistent: true"],
            ],
            &["persistent"],
        ),
        ("list_watchers", &[], &[]),
        ("update_watcher", &[], &["persistent"]),
        ("delete_watcher", &[], &[]),
        (
            "create_inbound_webhook",
            &[
                &["URL itself is the secret", "URL is the secret"],
                &["regenerate", "rotate", "delete"],
            ],
            &[],
        ),
        (
            "create_mcp_integration",
            &[
                &["mcp_<name>_"],
                &["next turn"],
                &["ask_user"],
                &["VERIFY THE PACKAGE EXISTS"],
                &["npm view"],
            ],
            &[],
        ),
    ];
    for (name, phrase_groups, properties) in tools {
        assert!(names.contains(&name), "{name} in builtin_tool_names()");
        let def = defs
            .iter()
            .find(|t| t.name.as_str() == name)
            .unwrap_or_else(|| panic!("{name} in get_tool_definitions()"));
        let desc = def.description.as_deref().unwrap_or_default();
        for group in phrase_groups {
            assert!(
                group.iter().any(|p| desc.contains(p)),
                "{name}: {group:?} in {desc}"
            );
        }
        for property in properties {
            let schema = def.schema.as_ref().expect("schema");
            assert!(
                schema["properties"][property].is_object(),
                "{name}: {property}"
            );
        }
    }
}

/// Creators see watchers targeting others (like schedules), targets see
/// watchers others aimed at them, and other kinds never leak in; attached
/// watchers also surface in the generic per-agent query.
#[tokio::test]
async fn watchers_surface_in_visibility_and_attachment_queries() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let alice_self = seed(&pool, &alice.id, &alice.id, "alice_tg").await;
    let bob_for_alice = seed(&pool, &bob.id, &alice.id, "bob_external").await;
    let alice_for_bob = seed(&pool, &alice.id, &bob.id, "alice_for_bob").await;
    let schedule =
        json!({"kind": "schedule", "cron": "0 0 9 * * *", "message": "morning", "enabled": true});
    seed_integration(
        &pool,
        "schedule",
        "noisy_schedule",
        &schedule,
        &alice.id,
        &[&alice.id],
    )
    .await;

    let visible = db::list_integrations_of_kind_visible_to_agent(&pool, "watcher", &alice.id)
        .await
        .unwrap();
    let mut ids: Vec<&str> = visible.iter().map(|i| i.id.as_str()).collect();
    ids.sort();
    let mut expected = [
        alice_self.as_str(),
        bob_for_alice.as_str(),
        alice_for_bob.as_str(),
    ];
    expected.sort();
    assert_eq!(ids, expected, "own, aimed at alice, and alice's for bob");
    assert!(
        visible.iter().all(|i| i.kind == "watcher"),
        "schedule must not leak"
    );

    let attached = db::get_integrations_for_agent(&pool, &alice.id)
        .await
        .unwrap();
    let mut titles: Vec<(&str, &str)> = attached
        .iter()
        .map(|i| (i.kind.as_str(), i.title.as_str()))
        .collect();
    titles.sort();
    let expected = [
        ("schedule", "noisy_schedule"),
        ("watcher", "alice_tg"),
        ("watcher", "bob_external"),
    ];
    assert_eq!(titles, expected);
}

/// The kind-agnostic auth helper admits the creator or an attached agent.
#[tokio::test]
async fn require_integration_owner_or_attached_reused_for_watcher_creator() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let charlie = create_test_agent(&pool, "charlie", None).await;
    let id = seed(&pool, &alice.id, &bob.id, "by_alice").await;
    let integration = integration_row(&pool, &id).await;

    for (agent, allowed, why) in [
        (&alice, true, "creator, not attached"),
        (&bob, true, "attached, not creator"),
        (&charlie, false, "unrelated agent"),
    ] {
        let verdict = require_integration_owner_or_attached(&pool, &agent.id, &integration).await;
        assert_eq!(verdict.is_ok(), allowed, "{why}");
    }
}

/// `detach_or_delete_integration` deletes the row only with the last attachment.
#[tokio::test]
async fn delete_watcher_path_deletes_only_with_last_attachment() {
    for shared in [false, true] {
        let pool = test_pool().await;
        let alice = create_test_agent(&pool, "alice", None).await;
        let bob = create_test_agent(&pool, "bob", None).await;
        let id = seed(&pool, &alice.id, &alice.id, "w").await;
        if shared {
            db::create_agent_integration(&pool, &bob.id, &id)
                .await
                .unwrap();
        }

        let outcome = db::detach_or_delete_integration(&pool, &alice.id, &id)
            .await
            .unwrap();

        let row = db::get_integration(&pool, &id).await.unwrap();
        if shared {
            assert_eq!(outcome, DetachOutcome::Detached, "shared");
            assert!(row.is_some(), "shared: row survives");
            let agents = db::get_agents_for_integration(&pool, &id).await.unwrap();
            let ids = agents.iter().map(|a| &a.id).collect::<Vec<_>>();
            assert_eq!(ids, [&bob.id], "shared: only bob stays attached");
        } else {
            assert_eq!(outcome, DetachOutcome::DetachedAndDeleted, "sole");
            assert!(row.is_none(), "sole: row is gone after the last detach");
        }
    }
}

/// A config patch must not clobber `kind`, or `list_due_watchers` loses the row.
#[tokio::test]
async fn update_integration_patches_watcher_config_and_keeps_kind() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let id = seed(&pool, &alice.id, &alice.id, "w").await;
    let cfg = fetch_config(&pool, &id).await;
    assert!(
        cfg.enabled && !cfg.persistent,
        "seed is enabled and ephemeral"
    );
    let patched = WatcherConfig {
        enabled: false,
        persistent: true,
        ..cfg
    };

    let config = serde_json::to_string(&patched).unwrap();
    db::update_integration(&pool, &id, None, Some(&config), None)
        .await
        .unwrap();

    assert_eq!(integration_row(&pool, &id).await.kind, "watcher");
    let post = fetch_config(&pool, &id).await;
    assert!(!post.enabled && post.persistent, "both fields round-trip");
}

#[tokio::test]
async fn integration_target_for_event_picks_caller_when_attached() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let id = seed(&pool, &alice.id, &alice.id, "w").await;
    let integration = integration_row(&pool, &id).await;
    let target = integration_target_for_event(&pool, &alice.id, &integration).await;
    assert_eq!(target, alice.id);
}
