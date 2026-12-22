//! The curated integration catalog: `list_common_integrations`,
//! `install_common_integration`, and the post-credential-completion seed
//! hook that wakes catalog-installed watchers.

use axum::http::StatusCode;
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use saturn::tools::mcp_catalog::{catalog, find_by_slug};
use saturn::watcher::{seed_if_credentials_ready, watchers_dependent_on_mcp};
use serde_json::{json, Value};

use super::support::seed_attached;
use crate::common::{
    create_test_agent, exec, exec_tool, scalar, test_app, test_pool, Api, ToolResultExt,
};

/// A revert of the attach/search rename must not re-expose the legacy names.
#[test]
fn integration_attach_tools_use_post_rename_names() {
    let names = saturn::tools::builtin_tool_names();
    let defs = saturn::tools::get_tool_definitions();
    for (name, registered) in [
        ("attach_integration", true),
        ("search_integrations", true),
        ("connect_effect", false),
        ("search_effects", false),
    ] {
        let named = names.contains(&name);
        assert_eq!(named, registered, "{name} in builtin_tool_names()");
        let defined = defs.iter().any(|t| t.name.as_str() == name);
        assert_eq!(defined, registered, "{name} in get_tool_definitions()");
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
    // Pins the load-bearing "try before create_mcp_integration" claim.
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
fn telegram_entry_is_named_and_tagged_for_chat() {
    let entry = find_by_slug("telegram").expect("telegram must exist in catalog");
    assert_eq!(entry.name, "Telegram");
    assert!(entry.tags.iter().any(|t| t == "chat"));
}

/// Bot API rejects @username for sendMessage; the numeric-chat_id warning
/// must appear both in the tool description and the chat_id schema property.
#[test]
fn telegram_send_message_warns_chat_id_must_be_numeric() {
    let entry = find_by_slug("telegram").expect("telegram must exist in catalog");
    let http = entry
        .http_integration
        .expect("telegram must have http_integration half");
    let desc = &http.tool_description;
    assert!(
        desc.contains("numeric"),
        "tool description must call out the numeric requirement: {desc}"
    );
    assert!(
        desc.contains("NOT") && desc.contains("username"),
        "tool description must explicitly reject usernames: {desc}"
    );
    let chat_id = http.body_schema["properties"]["chat_id"]["description"]
        .as_str()
        .expect("chat_id schema property must have a description");
    assert!(
        chat_id.contains("Numeric") || chat_id.contains("numeric"),
        "chat_id schema description must say numeric: {chat_id}"
    );
    assert!(
        chat_id.contains("NOT") && chat_id.contains("@username"),
        "chat_id schema description must explicitly reject @username: {chat_id}"
    );
}

#[test]
fn every_catalog_entry_has_exactly_one_install_strategy() {
    for entry in catalog() {
        assert!(
            entry.remote_mcp.is_some()
                ^ (entry.watcher.is_some() || entry.http_integration.is_some()),
            "catalog entry '{}' must have exactly one install strategy",
            entry.slug
        );
    }
}

/// Watcher whose one credential_ref names `mcp:{mcp_id}:{env_var}`;
/// `next_fire_at` stays NULL so seed behavior is observable.
async fn seed_watcher_with_mcp_ref(
    pool: &db::SqlitePool,
    agent: &str,
    mcp_id: &str,
    env_var: &str,
) -> String {
    let cfg: WatcherConfig = serde_json::from_value(json!({
        "poll_command": "echo $TOKEN",
        "interval_seconds": 0,
        "on_fire_message": "fired",
        "timeout_seconds": 30,
        "last_errors_version": 1,
        "credential_refs": [{
            "name": "TOKEN",
            "source_credential_id": null,
            "source_credential_name": format!("mcp:{mcp_id}:{env_var}"),
        }],
    }))
    .unwrap();
    let config = serde_json::to_value(&cfg).unwrap();
    seed_attached(pool, "watcher", agent, "test_watcher", config)
        .await
        .id
}

/// A watcher seeds once every referenced credential exists (an unanswered
/// ask_user leaves it unseeded), and only once.
#[tokio::test]
async fn seed_if_credentials_ready_seeds_once_when_credential_exists() {
    for credential_present in [true, false] {
        let pool = test_pool().await;
        let alice = create_test_agent(&pool, "alice", None).await;
        if credential_present {
            let user = db::create_user(&pool, "alice-user").await.unwrap();
            let key = crate::common::test_credential_key();
            let blob = saturn::credentials::encrypt(&key, "fake-token");
            db::create_credential(&pool, &user.id, "mcp:fake-mcp:TOKEN", blob)
                .await
                .unwrap();
        }
        let watcher_id = seed_watcher_with_mcp_ref(&pool, &alice.id, "fake-mcp", "TOKEN").await;

        let seeded = seed_if_credentials_ready(&pool, &watcher_id).await.unwrap();
        assert_eq!(
            seeded, credential_present,
            "credential {credential_present}"
        );
        let row = db::get_integration(&pool, &watcher_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.next_fire_at.is_some(),
            credential_present,
            "next_fire_at is set iff seeded"
        );
        let again = seed_if_credentials_ready(&pool, &watcher_id).await.unwrap();
        assert!(!again, "a second call is a no-op");
    }
}

/// Only still-pending watchers of that MCP id match, never other kinds whose
/// config merely names it (the SQL filters by kind, not just json_each).
#[tokio::test]
async fn watchers_dependent_on_mcp_finds_only_pending_watchers() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let w1 = seed_watcher_with_mcp_ref(&pool, &alice.id, "mcp-A", "TOKEN").await;
    seed_watcher_with_mcp_ref(&pool, &alice.id, "mcp-B", "TOKEN").await;
    let w3 = seed_watcher_with_mcp_ref(&pool, &alice.id, "mcp-A", "TOKEN").await;
    let sql = "UPDATE integrations SET next_fire_at = 1000 WHERE id = ?";
    exec(&pool, sql, &[&w3]).await;
    let decoy = json!({
        "kind": "schedule",
        "cron": "0 0 * * * *",
        "message": "decoy",
        "credential_refs": [{
            "name": "TOKEN",
            "source_credential_name": "mcp:fake-mcp:TOKEN"
        }],
    });
    seed_attached(&pool, "schedule", &alice.id, "decoy", decoy).await;

    let deps = watchers_dependent_on_mcp(&pool, "mcp-A").await.unwrap();
    assert_eq!(deps, vec![w1]);
    let deps = watchers_dependent_on_mcp(&pool, "fake-mcp").await.unwrap();
    assert!(deps.is_empty(), "non-watcher kinds must be excluded");
}

#[tokio::test]
async fn catalog_chat_install_collects_all_tokens_then_uninstalls_only_the_pair() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "agent with `ticks`", None).await;
    let id = &agent.id;
    let run = |tool, args| exec_tool(&pool, id, tool, args);
    let inbox = format!("/api/v1/agents/{id}/inbox");
    for (slug, args, env) in [
        (
            "discord",
            json!({"slug":"discord","channel_id":"123","user_id":"234"}),
            "DISCORD_BOT_TOKEN",
        ),
        ("slack", json!({"slug":"slack"}), "SLACK_BOT_TOKEN"),
        ("telegram", json!({"slug":"telegram"}), "TELEGRAM_BOT_TOKEN"),
    ] {
        let listed = run("list_common_integrations", json!({"search":slug}))
            .await
            .ok();
        assert_eq!(
            listed["integrations"][0]["halves"],
            json!(["http", "watcher"])
        );
        if slug == "discord" {
            let start = run("install_common_integration", json!({"slug":slug}))
                .await
                .ok();
            assert_eq!(start["status"], "needs_setup");
            assert_eq!(start["setup"], listed["integrations"][0]["setup"]);
        }
        if slug != "telegram" {
            let dm = json!({"slug":slug,"channel_id":"D0123456789"});
            run("install_common_integration", dm).await.err();
            assert!(db::get_integrations_for_agent(&pool, id)
                .await
                .unwrap()
                .is_empty());
        }
        let result = run("install_common_integration", args.clone()).await.ok();
        assert_eq!(result["status"], "pending_credentials");
        let note = find_by_slug(slug).unwrap().post_install_note.unwrap();
        assert!(result["note"].as_str().unwrap().ends_with(&note));
        let prompts = result["pending_credential_callback_ids"]
            .as_array()
            .unwrap();
        assert_eq!(prompts.len(), if slug == "slack" { 2 } else { 1 });
        let watcher_id = result["watcher_integration_id"].as_str().unwrap();
        let sender_id = result["http_integration_id"].as_str().unwrap();
        for prompt in prompts {
            let sql = "SELECT purpose FROM callbacks WHERE id=? AND purpose_ref=?";
            let purpose: String = scalar(&pool, sql, &[prompt.as_str().unwrap(), watcher_id]).await;
            assert_eq!(purpose, "watcher_credential");
        }
        let watcher = db::get_integration(&pool, watcher_id)
            .await
            .unwrap()
            .unwrap();
        assert!(watcher.next_fire_at.is_none());
        let mut other = args;
        other["name_prefix"] = json!("duplicate");
        run("install_common_integration", other).await.err();
        assert_eq!(
            db::get_integrations_for_agent(&pool, id)
                .await
                .unwrap()
                .len(),
            2
        );
        if slug == "slack" {
            let answer = json!({"callback_id":prompts[1],"payload":"xapp-synthetic-token"});
            let reply = api.post(&inbox, answer).await;
            assert!(reply.status.is_success(), "{}", reply.text);
            let pending = run("list_watchers", json!({})).await.ok();
            assert_eq!(pending["watchers"][0]["status"], "pending_credentials");
            assert!(db::get_integration(&pool, watcher_id)
                .await
                .unwrap()
                .unwrap()
                .next_fire_at
                .is_none());
        }
        let answer = json!({"callback_id":prompts[0],"payload":"xoxb-synthetic-token"});
        let reply = api.post(&inbox, answer).await;
        assert!(reply.status.is_success(), "{}", reply.text);
        let watcher = db::get_integration(&pool, watcher_id)
            .await
            .unwrap()
            .unwrap();
        assert!(watcher.next_fire_at.is_some());
        if slug == "slack" {
            let ready = run("list_watchers", json!({})).await.ok();
            assert_eq!(ready["watchers"][0]["status"], "idle");
            assert_eq!(ready["watchers"][0]["slack"]["paired"], false);
            assert_eq!(
                watcher.config["common_install"]["allowed_user_ids"],
                json!([])
            );
            assert!(watcher.config["common_install"].get("channel_id").is_none());
            assert!(ready["watchers"][0]["last_poll_outcome"].is_null());
        }
        let edit = json!({"config_patch":{"kind":"http","tool_description":"Updated description"}});
        let edited = api
            .put(
                &format!("/api/v1/agents/{id}/integrations/{sender_id}"),
                edit,
            )
            .await;
        let editable = if slug == "telegram" {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(edited.status, editable, "{slug}");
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
        let refs = watcher.config["credential_refs"].as_array().unwrap();
        let env_ref = refs.iter().find(|r| r["name"] == env).unwrap();
        assert_eq!(env_ref["source_credential_name"], lookup);
        assert!(db::get_credential_id_by_name(&pool, &lookup)
            .await
            .unwrap()
            .is_some());
        if slug != "telegram" {
            let persistent = json!({"integration_id":watcher_id,"persistent":false});
            let error = run("update_watcher", persistent).await.err();
            assert!(error.contains("persistent delivery"), "{error}");
            let get = json!({"integration_id":sender_id,"method":"GET"});
            run("update_http_integration", get).await.err();
        }
        let manual = seed_attached(&pool, "schedule", id, slug, json!({})).await;
        let removed = run("uninstall_common_integration", json!({"name_prefix":slug}))
            .await
            .ok();
        if slug == "slack" {
            let app_token = format!("watcher:{watcher_id}:SLACK_APP_TOKEN");
            assert!(db::get_credential_id_by_name(&pool, &app_token)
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
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "google", None).await;
    let run = |tool, args| exec_tool(&pool, &agent.id, tool, args);
    for slug in ["gmail", "google-calendar"] {
        let catalog = find_by_slug(slug).unwrap().remote_mcp.unwrap();
        let created = run("install_common_integration", json!({"slug":slug}))
            .await
            .ok();
        assert_eq!(created["status"], "needs_authorization");
        let id = created["integration_id"].as_str().unwrap();
        let row = db::get_integration(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.config["server_target"], catalog.url);
        let replacement = json!({
            "name": slug,
            "url": row.config["server_target"],
            "oauth_guide": {"steps": ["Use different instructions"]}
        });
        run("create_remote_mcp_integration", replacement)
            .await
            .err();
        let row = db::get_integration(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.config["oauth_guide"], catalog.oauth_guide);
        assert_eq!(row.config["status"], "needs_authorization");
        assert_eq!(row.config["available_tools"], json!([]));
        run("uninstall_common_integration", json!({"name_prefix":slug}))
            .await
            .ok();
        assert!(db::get_integration(&pool, id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn bubbles_requires_a_public_connector_and_shows_it_before_authorization() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "pages", None).await;
    let run = |tool, args| exec_tool(&pool, &agent.id, tool, args);
    for url in [
        "",
        "https://example.org/mcp/bub_private",
        "http://localhost/mcp",
    ] {
        let args = json!({"slug":"bubbles","bubbles_url":url});
        run("install_common_integration", args).await.err();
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
        let created = run("install_common_integration", args).await.ok();
        assert_eq!(created["server"], site);
        assert_eq!(created["status"], "needs_authorization");
        let path = format!("/api/v1/agents/{}/integration-embeds", agent.id);
        let embeds = api.get(&path).await.body;
        assert_eq!(embeds[0]["name"], format!("bubbles · {site}"));
        assert_eq!(embeds[0]["can_authorize"], true);
        run(
            "uninstall_common_integration",
            json!({"name_prefix":"bubbles"}),
        )
        .await
        .ok();
    }
}

#[tokio::test]
async fn focused_setup_requests_offer_public_app_creation_and_authorization_without_installing() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "new user", None).await;
    let list = |args| exec_tool(&pool, &agent.id, "list_common_integrations", args);
    let all = list(json!({})).await.ok();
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
        let result = list(json!({"search":request})).await.ok();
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
