//! Tests for the curated integration catalog: `list_common_integrations`,
//! `install_common_integration`, and the post-credential-completion seed
//! hook that wakes catalog-installed watchers.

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

// Locks the connect_effect/search_effects rename to attach_integration/
// search_integrations — a revert must not silently re-expose legacy names.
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
    // Pins the load-bearing "try before create_mcp_integration" claim in the desc.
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
    // Telegram = watcher (Collect + long-poll) + http integration
    // (UrlInline + ReuseFromCompanionWatcher).
    let entry = find_by_slug("telegram").expect("telegram must exist in catalog");
    assert_eq!(entry.name, "Telegram");
    assert!(entry.tags.iter().any(|t| t == "chat"));
    let watcher = entry.watcher.expect("telegram must have watcher half");
    assert_eq!(watcher.interval_seconds, 0);
    let WatcherCredentialStrategy::Collect { specs } = watcher.credential_strategy;
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "TELEGRAM_BOT_TOKEN");
    assert!(
        entry.http_integration.is_some(),
        "telegram must have http_integration half for outbound"
    );
}

#[test]
fn telegram_send_message_warns_chat_id_must_be_numeric() {
    // Bot API rejects @username for sendMessage; the numeric-chat_id warning
    // must appear both in the tool description and the chat_id schema property.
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
    for entry in catalog() {
        assert!(
            entry.remote_mcp.is_some()
                ^ (entry.watcher.is_some() || entry.http_integration.is_some()),
            "catalog entry '{}' must have exactly one install strategy",
            entry.slug
        );
    }
}

/// Builds a minimal kind=watcher row with one credential_ref pointing at
/// mcp_id+env_var; `next_fire_at` stays NULL so seed behavior is observable.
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
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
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
    let user = db::create_user(&pool, "alice-user").await.unwrap();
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
    let user = db::create_user(&pool, "alice-user").await.unwrap();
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

    // w1 + w3 depend on mcp-A (w3 already seeded), w2 on mcp-B; query for
    // mcp-A must return only the still-pending w1.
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

    // Decoy schedule with "mcp:foo:" in its config: defense-in-depth check
    // that the SQL filter rejects by kind, not just the json_each match.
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

use crate::common::{create_test_agent, exec_tool, test_app_authed};
use saturn::tools::ToolResult;
use serde_json::{json, Value};
use tower::ServiceExt;

fn success(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(data) => data,
        ToolResult::Error(e) => panic!("tool failed: {e}"),
        _ => panic!("unexpected binary"),
    }
}

#[tokio::test]
async fn catalog_chat_install_collects_all_tokens_then_uninstalls_only_the_pair() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "agent with `ticks`", None).await;
    let id = &agent.id;
    for (slug, args, env) in [
        (
            "discord",
            json!({"slug":"discord","channel_id":"123","user_id":"234"}),
            "DISCORD_BOT_TOKEN",
        ),
        ("slack", json!({"slug":"slack"}), "SLACK_BOT_TOKEN"),
        ("telegram", json!({"slug":"telegram"}), "TELEGRAM_BOT_TOKEN"),
    ] {
        let listed = success(
            exec_tool(
                &pool,
                id,
                "list_common_integrations",
                json!({"search":slug}),
            )
            .await,
        );
        assert_eq!(
            listed["integrations"][0]["halves"],
            json!(["http", "watcher"])
        );
        if slug == "discord" {
            let start = success(
                exec_tool(
                    &pool,
                    id,
                    "install_common_integration",
                    json!({"slug":slug}),
                )
                .await,
            );
            assert_eq!(start["status"], "needs_setup");
            assert_eq!(start["setup"], listed["integrations"][0]["setup"]);
        }
        if slug != "telegram" {
            assert!(matches!(
                exec_tool(
                    &pool,
                    id,
                    "install_common_integration",
                    json!({"slug":slug,"channel_id":"D0123456789"})
                )
                .await,
                ToolResult::Error(_)
            ));
            assert!(db::get_integrations_for_agent(&pool, id)
                .await
                .unwrap()
                .is_empty());
        }
        let result =
            success(exec_tool(&pool, id, "install_common_integration", args.clone()).await);
        assert_eq!(result["status"], "pending_credentials");
        assert!(result["note"]
            .as_str()
            .unwrap()
            .ends_with(&find_by_slug(slug).unwrap().post_install_note.unwrap()));
        let prompts = result["pending_credential_callback_ids"]
            .as_array()
            .unwrap();
        assert_eq!(prompts.len(), if slug == "slack" { 2 } else { 1 });
        let watcher_id = result["watcher_integration_id"].as_str().unwrap();
        let sender_id = result["http_integration_id"].as_str().unwrap();
        for prompt in prompts {
            let purpose: String =
                sqlx::query_scalar("SELECT purpose FROM callbacks WHERE id=? AND purpose_ref=?")
                    .bind(prompt.as_str().unwrap())
                    .bind(watcher_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(purpose, "watcher_credential");
        }
        let watcher = db::get_integration(&pool, watcher_id)
            .await
            .unwrap()
            .unwrap();
        assert!(watcher.next_fire_at.is_none());
        let mut other = args;
        other["name_prefix"] = json!("duplicate");
        assert!(matches!(
            exec_tool(&pool, id, "install_common_integration", other).await,
            ToolResult::Error(_)
        ));
        assert_eq!(
            db::get_integrations_for_agent(&pool, id)
                .await
                .unwrap()
                .len(),
            2
        );
        if slug == "slack" {
            let response = app
                .clone()
                .oneshot(crate::common::json_req(
                    axum::http::Method::POST,
                    &format!("/api/v1/agents/{id}/inbox"),
                    &cookie,
                    &json!({"callback_id":prompts[1],"payload":"xapp-synthetic-token"}),
                ))
                .await
                .unwrap();
            assert!(response.status().is_success());
            let pending = success(exec_tool(&pool, id, "list_watchers", json!({})).await);
            assert_eq!(pending["watchers"][0]["status"], "pending_credentials");
            assert!(db::get_integration(&pool, watcher_id)
                .await
                .unwrap()
                .unwrap()
                .next_fire_at
                .is_none());
        }
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::post(format!("/api/v1/agents/{id}/inbox"))
                    .header("content-type", "application/json")
                    .header("Cookie", &cookie)
                    .body(axum::body::Body::from(
                        json!({"callback_id":prompts[0],"payload":"xoxb-synthetic-token"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success());
        let watcher = db::get_integration(&pool, watcher_id)
            .await
            .unwrap()
            .unwrap();
        assert!(watcher.next_fire_at.is_some());
        if slug == "slack" {
            let ready = success(exec_tool(&pool, id, "list_watchers", json!({})).await);
            assert_eq!(ready["watchers"][0]["status"], "idle");
            assert_eq!(ready["watchers"][0]["slack"]["paired"], false);
            assert_eq!(
                watcher.config["common_install"]["allowed_user_ids"],
                json!([])
            );
            assert!(watcher.config["common_install"].get("channel_id").is_none());
            assert!(ready["watchers"][0]["last_poll_outcome"].is_null());
        }
        let edited = app
            .clone()
            .oneshot(crate::common::json_req(
                axum::http::Method::PUT,
                &format!("/api/v1/agents/{id}/integrations/{sender_id}"),
                &cookie,
                &json!({"config_patch":{"kind":"http","tool_description":"Updated description"}}),
            ))
            .await
            .unwrap();
        assert_eq!(edited.status(), if slug == "telegram" { 200 } else { 400 });
        let sender = db::get_integration(&pool, sender_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sender.config["common_install"],
            watcher.config["common_install"]
        );
        assert_eq!(sender.config["common_install"]["slug"], slug);
        let lookup = format!("watcher:{watcher_id}:{env}");
        assert_eq!(sender.config["credential_lookup_name"], lookup);
        assert_eq!(sender.config["credential_status"], "set");
        assert_eq!(
            watcher.config["credential_refs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == env)
                .unwrap()["source_credential_name"],
            lookup
        );
        assert!(db::get_credential_id_by_name(&pool, &lookup)
            .await
            .unwrap()
            .is_some());
        if slug != "telegram" {
            assert!(
                matches!(exec_tool(&pool,id,"update_watcher",json!({"integration_id":watcher_id,"persistent":false})).await, ToolResult::Error(msg) if msg.contains("persistent delivery"))
            );
            assert!(matches!(
                exec_tool(
                    &pool,
                    id,
                    "update_http_integration",
                    json!({"integration_id":sender_id,"method":"GET"})
                )
                .await,
                ToolResult::Error(_)
            ));
        }
        let manual = db::create_integration(
            &pool,
            "schedule",
            "schedule",
            slug,
            "{}",
            true,
            "self_only",
            "agent",
            id,
        )
        .await
        .unwrap();
        db::create_agent_integration(&pool, id, &manual.id)
            .await
            .unwrap();
        let removed = success(
            exec_tool(
                &pool,
                id,
                "uninstall_common_integration",
                json!({"name_prefix":slug}),
            )
            .await,
        );
        if slug == "slack" {
            assert!(db::get_credential_id_by_name(
                &pool,
                &format!("watcher:{watcher_id}:SLACK_APP_TOKEN")
            )
            .await
            .unwrap()
            .is_none());
        }
        assert_eq!(removed["removed"].as_array().unwrap().len(), 2);
        assert!(db::get_credential_id_by_name(&pool, &lookup)
            .await
            .unwrap()
            .is_none());
        assert!(db::get_integration(&pool, &manual.id)
            .await
            .unwrap()
            .is_some());
        db::delete_integration(&pool, &manual.id).await.unwrap();
    }
}

#[tokio::test]
async fn google_catalog_parks_for_consent_without_connecting_anonymous_tools() {
    let pool = crate::common::test_pool().await;
    let agent = create_test_agent(&pool, "google", None).await;
    for slug in ["gmail", "google-calendar"] {
        let catalog = find_by_slug(slug).unwrap().remote_mcp.unwrap();
        let created = success(
            exec_tool(
                &pool,
                &agent.id,
                "install_common_integration",
                json!({"slug":slug}),
            )
            .await,
        );
        assert_eq!(created["status"], "needs_authorization");
        let id = created["integration_id"].as_str().unwrap();
        let row = db::get_integration(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.config["server_target"], catalog.url);
        let replacement = json!({
            "name": slug,
            "url": row.config["server_target"],
            "oauth_guide": {"steps": ["Use different instructions"]}
        });
        assert!(matches!(
            exec_tool(
                &pool,
                &agent.id,
                "create_remote_mcp_integration",
                replacement
            )
            .await,
            ToolResult::Error(_)
        ));
        let row = db::get_integration(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.config["oauth_guide"], catalog.oauth_guide);
        assert_eq!(row.config["status"], "needs_authorization");
        assert_eq!(row.config["available_tools"], json!([]));
        success(
            exec_tool(
                &pool,
                &agent.id,
                "uninstall_common_integration",
                json!({"name_prefix":slug}),
            )
            .await,
        );
        assert!(db::get_integration(&pool, id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn bubbles_requires_a_public_connector_and_shows_it_before_authorization() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "pages", None).await;
    for url in [
        "",
        "https://example.org/mcp/bub_private",
        "http://localhost/mcp",
    ] {
        assert!(matches!(
            exec_tool(
                &pool,
                &agent.id,
                "install_common_integration",
                json!({"slug":"bubbles","bubbles_url":url})
            )
            .await,
            ToolResult::Error(_)
        ));
    }
    assert!(db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
    for (site, args) in [
        (
            "https://test-app.trybubbles.ai/mcp",
            json!({"slug":"bubbles"}),
        ),
        (
            "https://pages.example.org/mcp",
            json!({"slug":"bubbles","bubbles_url":"https://pages.example.org/mcp"}),
        ),
    ] {
        let created =
            success(exec_tool(&pool, &agent.id, "install_common_integration", args).await);
        assert_eq!(created["server"], site);
        assert_eq!(created["status"], "needs_authorization");
        let path = format!("/api/v1/agents/{}/integration-embeds", agent.id);
        let embeds = crate::common::body_json(
            app.clone()
                .oneshot(crate::common::get_req(&path, &cookie))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(embeds[0]["name"], format!("bubbles · {site}"));
        assert_eq!(embeds[0]["can_authorize"], true);
        success(
            exec_tool(
                &pool,
                &agent.id,
                "uninstall_common_integration",
                json!({"name_prefix":"bubbles"}),
            )
            .await,
        );
    }
}

#[tokio::test]
async fn focused_setup_requests_offer_public_app_creation_and_authorization_without_installing() {
    let pool = crate::common::test_pool().await;
    let agent = create_test_agent(&pool, "new user", None).await;
    let all = success(exec_tool(&pool, &agent.id, "list_common_integrations", json!({})).await);
    assert!(all["integrations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i.get("setup").is_none()));
    for (request, slug) in [
        ("set up Slack", "slack"),
        ("set up Discord", "discord"),
        ("set up Gmail", "gmail"),
        ("set up Google Calendar", "google-calendar"),
        ("set up Bubbles", "bubbles"),
    ] {
        let result = success(
            exec_tool(
                &pool,
                &agent.id,
                "list_common_integrations",
                json!({"search":request}),
            )
            .await,
        );
        assert_eq!(result["count"], 1);
        let setup = &result["integrations"][0]["setup"];
        assert_eq!(setup["slug"], slug);
        match slug {
            "slack" => {
                assert_eq!(setup["ask_user_fields"], json!([]));
                let url = url::Url::parse(setup["start_url"].as_str().unwrap()).unwrap();
                assert_eq!(url.origin().ascii_serialization(), "https://api.slack.com");
                assert_eq!(url.path(), "/apps");
                let pairs: Vec<_> = url.query_pairs().collect();
                assert_eq!(pairs.len(), 2);
                assert_eq!(pairs[0], ("new_app".into(), "1".into()));
                assert_eq!(pairs[1].0, "manifest_json");
                let manifest: Value = serde_json::from_str(&pairs[1].1).unwrap();
                assert_eq!(manifest, setup["manifest"]);
                assert_eq!(
                    manifest["settings"],
                    json!({"socket_mode_enabled":true,"event_subscriptions":{"bot_events":["message.im"]}})
                );
                assert_eq!(
                    manifest["oauth_config"]["scopes"],
                    json!({"bot":["im:history","chat:write","assistant:write"]})
                );
                assert_eq!(
                    manifest["features"]["agent_view"],
                    json!({"agent_description":"Chat with your Saturn agent"})
                );
                assert_eq!(
                    manifest["features"]["app_home"],
                    json!({"agent_tasks_enabled":false,"messages_tab_enabled":true,"messages_tab_read_only_enabled":false})
                );
            }
            "discord" => assert_eq!(setup["ask_user_fields"], json!(["channel_id", "user_id"])),
            _ => assert_eq!(
                setup["authorization_form"],
                find_by_slug(slug).unwrap().remote_mcp.unwrap().oauth_guide
            ),
        }
    }
    assert!(db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}
