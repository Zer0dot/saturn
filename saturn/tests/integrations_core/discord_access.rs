use crate::common::{
    body_json, create_test_agent, exec_tool, json_req, make_test_cookie, test_app_authed,
};
use axum::{
    http::{Method, StatusCode},
    Router,
};
use saturn::{db, tools::ToolResult};
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "synthetic-discord-token";
const INSTALL: &str = "install_common_integration";

struct Discord {
    app: Router,
    pool: db::SqlitePool,
    cookie: String,
    agent: String,
    watcher: String,
}

impl Discord {
    async fn connect(args: Value) -> Self {
        let (app, pool, cookie) = test_app_authed().await;
        let agent = create_test_agent(&pool, "discord-agent", None).await.id;
        let result = match exec_tool(&pool, &agent, INSTALL, args).await {
            ToolResult::Success(data) => data,
            ToolResult::Error(e) => panic!("Discord install failed: {e}"),
            _ => panic!("unexpected binary response"),
        };
        let d = Self {
            watcher: result["watcher_integration_id"]
                .as_str()
                .unwrap()
                .to_string(),
            app,
            pool,
            cookie,
            agent,
        };
        assert_eq!(result["status"], "pending_credentials");
        let prompts = result["pending_credential_callback_ids"]
            .as_array()
            .unwrap();
        assert_eq!(prompts.len(), 1);
        let id = prompts[0].as_str().unwrap();
        assert_eq!(d.reply(&d.cookie, id, TOKEN).await, StatusCode::CREATED);
        let cb = db::get_callback(&d.pool, id).await.unwrap().unwrap();
        assert!(!serde_json::to_string(&cb).unwrap().contains(TOKEN));
        d
    }

    async fn update(&self, mut fields: Value) -> ToolResult {
        fields["integration_id"] = json!(self.watcher);
        exec_tool(&self.pool, &self.agent, "update_watcher", fields).await
    }

    async fn reply(&self, cookie: &str, id: &str, answer: &str) -> StatusCode {
        let response = self
            .app
            .clone()
            .oneshot(json_req(
                Method::POST,
                &format!("/api/v1/agents/{}/inbox", self.agent),
                cookie,
                &json!({"callback_id":id,"payload":answer}),
            ))
            .await
            .unwrap();
        let status = response.status();
        assert!(!body_json(response).await.to_string().contains(TOKEN));
        status
    }

    async fn policy(&self) -> Value {
        let rows = db::get_integrations_for_agent(&self.pool, &self.agent)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        let watcher = rows.iter().find(|r| r.kind == "watcher").unwrap();
        let sender = rows.iter().find(|r| r.kind == "http").unwrap();
        assert!(watcher.next_fire_at.is_some());
        assert_eq!(
            watcher.config["common_install"],
            sender.config["common_install"]
        );
        assert_eq!(
            watcher.config["credential_refs"][0]["source_credential_name"],
            sender.config["credential_lookup_name"]
        );
        for row in &rows {
            assert!(!row.config.to_string().contains(TOKEN));
        }
        let policy = &watcher.config["common_install"];
        assert_eq!(policy["user_id"], "456");
        policy.clone()
    }

    async fn change(&self, args: Value) -> Value {
        let before = self.policy().await;
        let result = match self.update(args).await {
            ToolResult::Success(data) => data,
            ToolResult::Error(e) => panic!("Discord update failed: {e}"),
            _ => panic!("unexpected binary response"),
        };
        assert!(!result.to_string().contains(TOKEN));
        assert_eq!(result["status"], "approval_requested");
        let id = result["callback_id"].as_str().unwrap();
        let pending = db::get_awaiting_callbacks(&self.pool, &self.agent)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, id);
        assert_eq!(pending[0].purpose.as_deref(), Some("discord_access"));
        assert!(!serde_json::to_string(&pending).unwrap().contains(TOKEN));
        let other = make_test_cookie(&self.app, "other").await.unwrap();
        assert_eq!(
            self.reply(&other, id, "Approve").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(self.policy().await, before);
        assert_eq!(
            self.reply(&self.cookie, id, "Approve").await,
            StatusCode::CREATED
        );
        let updated = self.policy().await;
        assert_ne!(updated["revision"], before["revision"]);
        updated
    }
}

#[tokio::test]
async fn token_owner_can_allow_then_revoke_discord_users_without_recollecting_credentials() {
    let d = Discord::connect(json!({"slug":"discord","channel_id":"123","user_id":"456"})).await;
    let private = d.policy().await;
    assert_eq!(private["discord_mode"], "private");
    assert_eq!(private["allowed_user_ids"], json!([]));
    assert_eq!(private["allow_all"], false);
    for invalid in [
        json!({"channel_id":"999"}),
        json!({"user_id":"789","discord_mode":"dm"}),
        json!({"enabled":false,"allow_all":true}),
        json!({"allowed_user_ids":["*"]}),
    ] {
        assert!(matches!(d.update(invalid).await, ToolResult::Error(_)));
    }
    assert_eq!(d.policy().await, private);
    let shared = d.change(json!({"allowed_user_ids":["789"]})).await;
    assert_eq!(shared["discord_mode"], "shared");
    assert_eq!(shared["channel_id"], "123");
    assert_eq!(shared["allowed_user_ids"], json!(["789"]));
    assert_eq!(shared["allow_all"], false);
    let dm = d.change(json!({"discord_mode":"dm"})).await;
    assert_eq!(dm["discord_mode"], "dm");
    assert!(dm.get("channel_id").is_none());
    assert_eq!(dm["allowed_user_ids"], json!(["789"]));
    assert!(matches!(
        d.update(json!({"channel_id":"123","discord_mode":"private","allowed_user_ids":[]}))
            .await,
        ToolResult::Error(_)
    ));
    let open = d.change(json!({"allow_all":true})).await;
    assert_eq!(open["allowed_user_ids"], json!(["789"]));
    assert_eq!(open["allow_all"], true);
    let revoked = d.change(json!({"allowed_user_ids":[]})).await;
    assert_eq!(revoked["discord_mode"], "dm");
    assert_eq!(revoked["allow_all"], false);
    assert_eq!(revoked["allowed_user_ids"], json!([]));
    let prompts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM callbacks WHERE sender_id = ? AND purpose = 'watcher_credential'",
    )
    .bind(&d.agent)
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(prompts, 1);
}

#[tokio::test]
async fn discord_can_start_in_owner_only_dm_mode_without_a_server_channel() {
    let d = Discord::connect(json!({"slug":"discord","user_id":"456","discord_mode":"dm"})).await;
    let policy = d.policy().await;
    assert_eq!(policy["discord_mode"], "dm");
    assert!(policy.get("channel_id").is_none());
    assert_eq!(policy["allowed_user_ids"], json!([]));
    assert_eq!(policy["allow_all"], false);
    let open = d.change(json!({"allow_all":true})).await;
    assert_eq!(open["discord_mode"], "dm");
    assert_eq!(open["allow_all"], true);
    assert!(matches!(
        d.update(json!({"discord_mode":"both","channel_id":"123"}))
            .await,
        ToolResult::Error(_)
    ));
    let both = d
        .change(json!({"discord_mode":"both","channel_id":"123","allow_all":true}))
        .await;
    assert_eq!(both["allow_all"], true);
    assert_eq!(both["discord_mode"], "both");
    let restricted = d.change(json!({"allowed_user_ids":["789"]})).await;
    assert_eq!(restricted["allowed_user_ids"], json!(["789"]));
    assert_eq!(restricted["allow_all"], false);
    assert_eq!(restricted["discord_mode"], "both");
    assert_eq!(restricted["channel_id"], "123");
}

#[tokio::test]
async fn discord_preflight_asks_where_and_who_before_install_or_credentials() {
    let (_app, pool, _cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "discord-setup", None).await.id;
    let ToolResult::Success(data) =
        exec_tool(&pool, &agent, INSTALL, json!({"slug":"discord"})).await
    else {
        panic!("missing preflight")
    };
    assert_eq!(data["status"], "needs_setup");
    let guide = &data["setup"];
    assert_eq!(guide["ask_first"].as_array().unwrap().len(), 2);

    for invalid in [
        json!({"slug":"discord","channel_id":"123","user_id":"456","allowed_user_ids":["*"]}),
        json!({"slug":"discord","user_id":"456","discord_mode":"dm","channel_id":"123"}),
    ] {
        assert!(matches!(
            exec_tool(&pool, &agent, INSTALL, invalid).await,
            ToolResult::Error(_)
        ));
    }
    assert!(db::get_integrations_for_agent(&pool, &agent)
        .await
        .unwrap()
        .is_empty());
}
