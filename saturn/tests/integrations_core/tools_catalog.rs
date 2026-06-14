//! Tests for the curated MCP catalog — `list_common_integrations`,
//! `install_common_integration`, and the post-credential-completion
//! seed hook that wakes catalog-installed watchers.
//!
//! As with other tool tests in this crate, we exercise underlying
//! primitives (catalog data, db ops, watcher seed helper) rather than
//! constructing full `ToolContext` for `exec`. The exec wiring is a thin
//! wrapper.

use saturn::api::integrations::WatcherConfig;
use saturn::db;
use saturn::tools::mcp_catalog::{catalog, find_by_slug, WatcherCredentialStrategy};
use saturn::watcher::{seed_if_credentials_ready, watchers_dependent_on_mcp};

#[test]
fn catalog_tools_are_registered() {
    let names = saturn::tools::builtin_tool_names();
    for n in ["list_common_integrations", "install_common_integration"] {
        assert!(
            names.contains(&n),
            "{} must appear in builtin_tool_names()",
            n
        );
    }
    let defs = saturn::tools::get_tool_definitions();
    for n in ["list_common_integrations", "install_common_integration"] {
        assert!(
            defs.iter().any(|t| t.name.as_str() == n),
            "{} must appear in get_tool_definitions()",
            n
        );
    }
}

// Locks the connect_effect/search_effects → attach_integration/search_integrations
// rename: agents see only the new names, never the legacy ones. Without this
// assertion a future revert (or accidental re-registration) would silently
// re-expose the legacy surface.
#[test]
fn integration_attach_tools_use_post_rename_names() {
    let names = saturn::tools::builtin_tool_names();
    let defs = saturn::tools::get_tool_definitions();

    for n in ["attach_integration", "search_integrations"] {
        assert!(
            names.contains(&n),
            "{} must appear in builtin_tool_names()",
            n
        );
        assert!(
            defs.iter().any(|t| t.name.as_str() == n),
            "{} must appear in get_tool_definitions()",
            n
        );
    }

    for legacy in ["connect_effect", "search_effects"] {
        assert!(
            !names.contains(&legacy),
            "{} is the legacy name and must NOT be registered",
            legacy
        );
        assert!(
            !defs.iter().any(|t| t.name.as_str() == legacy),
            "{} is the legacy name and must NOT appear in get_tool_definitions()",
            legacy
        );
    }
}

#[test]
fn list_common_integrations_description_steers_agents_at_catalog_first() {
    let defs = saturn::tools::get_tool_definitions();
    let list = defs
        .iter()
        .find(|t| t.name.as_str() == "list_common_integrations")
        .expect("list_common_integrations must be registered");
    let desc = list.description.as_deref().unwrap_or_default();
    // Lock the load-bearing claim that the agent should try this first
    // before manual create_mcp_integration. Without this phrase the
    // tool's documentation is just describing the catalog rather than
    // asserting where it sits in the decision tree.
    assert!(
        desc.contains("BEFORE") || desc.contains("before"),
        "list_common_integrations must position itself as a first-try step"
    );
}

#[test]
fn install_common_integration_description_explains_credential_reuse() {
    let defs = saturn::tools::get_tool_definitions();
    let install = defs
        .iter()
        .find(|t| t.name.as_str() == "install_common_integration")
        .expect("install_common_integration must be registered");
    let desc = install.description.as_deref().unwrap_or_default();
    assert!(
        desc.contains("credential reuse") || desc.contains("prompted once"),
        "install_common_integration description must explain credential reuse so agents don't try to collect plaintext themselves"
    );
}

#[test]
fn telegram_entry_is_shaped_correctly() {
    // Catalog β: Telegram = watcher (Collect + long-poll) + http
    // integration (UrlInline + ReuseFromCompanionWatcher), no MCP.
    let entry = find_by_slug("telegram").expect("telegram must exist in catalog");
    assert_eq!(entry.name, "Telegram");
    assert!(entry.tags.iter().any(|t| t == "chat"));
    assert!(
        entry.mcp.is_none(),
        "telegram must NOT have an MCP half (catalog β)"
    );
    let watcher = entry.watcher.expect("telegram must have watcher half");
    assert_eq!(watcher.interval_seconds, 0);
    match watcher.credential_strategy {
        WatcherCredentialStrategy::Collect { specs } => {
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].name, "TELEGRAM_BOT_TOKEN");
        }
        _ => panic!("telegram watcher must Collect (it's the credential-collecting half)"),
    }
    assert!(
        entry.http_integration.is_some(),
        "telegram must have http_integration half for outbound"
    );
}

#[test]
fn telegram_send_message_warns_chat_id_must_be_numeric() {
    // The Bot API rejects @username for bot-initiated sendMessage. Agents
    // were silently passing the username from inbound watcher fires and
    // getting opaque API errors. Lock the warning in both the tool
    // description (where the LLM reads it before calling) and the chat_id
    // schema property (where structured arg-shape inspection happens).
    let entry = find_by_slug("telegram").expect("telegram must exist in catalog");
    let http = entry
        .http_integration
        .expect("telegram must have http_integration half");

    assert!(
        http.tool_description.contains("numeric"),
        "tool description must call out the numeric requirement: {}",
        http.tool_description
    );
    assert!(
        http.tool_description.contains("NOT")
            && (http.tool_description.contains("@username")
                || http.tool_description.contains("username")),
        "tool description must explicitly reject usernames: {}",
        http.tool_description
    );

    let chat_id_prop = http
        .body_schema
        .get("properties")
        .and_then(|p| p.get("chat_id"))
        .and_then(|c| c.get("description"))
        .and_then(|d| d.as_str())
        .expect("chat_id schema property must have a description");
    assert!(
        chat_id_prop.contains("Numeric") || chat_id_prop.contains("numeric"),
        "chat_id schema description must say numeric: {chat_id_prop}"
    );
    assert!(
        chat_id_prop.contains("NOT") && chat_id_prop.contains("@username"),
        "chat_id schema description must explicitly reject @username: {chat_id_prop}"
    );
}

#[test]
fn every_catalog_entry_has_at_least_one_half() {
    // A catalog entry with neither MCP nor watcher half is meaningless —
    // install_common_integration has nothing to do. Lock as invariant.
    for entry in catalog() {
        assert!(
            entry.mcp.is_some() || entry.watcher.is_some(),
            "catalog entry '{}' has neither mcp nor watcher half",
            entry.slug
        );
    }
}

#[test]
fn every_catalog_entry_with_reuse_strategy_has_companion_mcp() {
    // ReuseFromCompanionMcp without an mcp half is unrecoverable at
    // install time — guard at the catalog data level so misconfigured
    // entries never make it to runtime.
    for entry in catalog() {
        let Some(watcher) = entry.watcher.as_ref() else {
            continue;
        };
        if matches!(
            watcher.credential_strategy,
            WatcherCredentialStrategy::ReuseFromCompanionMcp { .. }
        ) {
            assert!(
                entry.mcp.is_some(),
                "catalog entry '{}' has ReuseFromCompanionMcp watcher but no companion MCP",
                entry.slug
            );
        }
    }
}

// =============================================================================
// Seed-hook tests — the post-credential-completion mechanism
// =============================================================================

/// Build a minimal kind=watcher integration row with one
/// credential_ref pointing at the given mcp_id+env_var. `next_fire_at`
/// stays NULL so we can observe seed behavior.
async fn seed_watcher_with_mcp_ref(
    pool: &db::SqlitePool,
    creator_agent_id: &str,
    mcp_integration_id: &str,
    mcp_env_var: &str,
) -> String {
    use saturn::api::integrations::CredentialRef;
    let cfg = WatcherConfig {
        poll_command: "echo $TOKEN".into(),
        interval_seconds: 0,
        on_fire_message: "fired".into(),
        timeout_seconds: 30,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: None,
            source_credential_name: format!("mcp:{}:{}", mcp_integration_id, mcp_env_var),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let config_str = serde_json::to_string(&cfg).unwrap();
    let row = db::create_integration(
        pool,
        "watcher",
        "watcher",
        "test_watcher",
        &config_str,
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap();
    db::create_agent_integration(pool, creator_agent_id, &row.id)
        .await
        .unwrap();
    row.id
}

#[tokio::test]
async fn seed_if_credentials_ready_seeds_when_credential_exists() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let user = db::create_user(&pool, "alice").await.unwrap();
    // Stash the credential the watcher's ref points at.
    let cred_key = crate::common::test_credential_key();
    let blob = saturn::credentials::encrypt(&cred_key, "fake-token");
    let cred_name = "mcp:fake-mcp:TOKEN";
    db::create_credential(&pool, &user.id, cred_name, blob)
        .await
        .unwrap();

    let watcher_id = seed_watcher_with_mcp_ref(&pool, &alice.id, "fake-mcp", "TOKEN").await;
    let seeded = seed_if_credentials_ready(&pool, &watcher_id).await.unwrap();
    assert!(
        seeded,
        "watcher with all credentials present must be seeded"
    );

    let row = db::get_integration(&pool, &watcher_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        row.next_fire_at.is_some(),
        "next_fire_at must be set after seed"
    );
}

#[tokio::test]
async fn seed_if_credentials_ready_skips_when_credential_missing() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    // Watcher references a credential that doesn't exist yet (the user
    // hasn't answered the ask_user). Must NOT seed.
    let watcher_id = seed_watcher_with_mcp_ref(&pool, &alice.id, "pending-mcp", "TOKEN").await;
    let seeded = seed_if_credentials_ready(&pool, &watcher_id).await.unwrap();
    assert!(
        !seeded,
        "watcher with missing credential must not be seeded"
    );

    let row = db::get_integration(&pool, &watcher_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.next_fire_at.is_none(), "next_fire_at must stay NULL");
}

#[tokio::test]
async fn seed_if_credentials_ready_idempotent_when_already_seeded() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let user = db::create_user(&pool, "alice").await.unwrap();
    let cred_key = crate::common::test_credential_key();
    let blob = saturn::credentials::encrypt(&cred_key, "x");
    db::create_credential(&pool, &user.id, "mcp:m:T", blob)
        .await
        .unwrap();

    let watcher_id = seed_watcher_with_mcp_ref(&pool, &alice.id, "m", "T").await;
    assert!(seed_if_credentials_ready(&pool, &watcher_id).await.unwrap());
    // Second call: already seeded, must return false (idempotent no-op).
    assert!(!seed_if_credentials_ready(&pool, &watcher_id).await.unwrap());
}

#[tokio::test]
async fn watchers_dependent_on_mcp_finds_pending_watchers() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    // Watcher 1 depends on mcp-A; Watcher 2 depends on mcp-B; Watcher 3
    // depends on mcp-A but is already seeded. Query for mcp-A should
    // return ONLY watcher 1.
    let w1 = seed_watcher_with_mcp_ref(&pool, &alice.id, "mcp-A", "TOKEN").await;
    let _w2 = seed_watcher_with_mcp_ref(&pool, &alice.id, "mcp-B", "TOKEN").await;
    let w3 = seed_watcher_with_mcp_ref(&pool, &alice.id, "mcp-A", "TOKEN").await;
    // Pretend w3 was already seeded.
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(1000_i64)
        .bind(&w3)
        .execute(&pool)
        .await
        .unwrap();

    let deps = watchers_dependent_on_mcp(&pool, "mcp-A").await.unwrap();
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0], w1);
}

#[tokio::test]
async fn watchers_dependent_on_mcp_excludes_unrelated_kinds() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    // A schedule that happens to have "mcp:foo:" in its config (it
    // wouldn't, but defense-in-depth: the SQL filter must reject by
    // kind, not just by the json_each match).
    let schedule_cfg = serde_json::json!({
        "kind": "schedule",
        "cron": "0 0 * * * *",
        "message": "decoy",
        "credential_refs": [{
            "name": "TOKEN",
            "source_credential_name": "mcp:fake-mcp:TOKEN"
        }],
    })
    .to_string();
    let s = db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "decoy",
        &schedule_cfg,
        true,
        "self_only",
        "agent",
        &alice.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &alice.id, &s.id)
        .await
        .unwrap();

    let deps = watchers_dependent_on_mcp(&pool, "fake-mcp").await.unwrap();
    assert_eq!(deps.len(), 0, "non-watcher kinds must be excluded");
}
