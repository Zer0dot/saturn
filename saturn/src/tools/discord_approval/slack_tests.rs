use super::*;

struct Slack {
    pool: SqlitePool,
    owner: String,
    agent: String,
    watcher: Integration,
    change: Change,
}

impl Slack {
    async fn paired(app_first: bool) -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "test", None, None, None, None, None, None, false)
            .await
            .unwrap()
            .id;
        let owner = db::create_user(&pool, "owner").await.unwrap().id;
        let watcher = db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent("watcher", "slack-watcher", "{}", &agent),
        )
        .await
        .unwrap()
        .id;
        let prior = json!({"slug":"slack","prefix":"slack","revision":"one","allowed_user_ids":["U2","U3"]});
        let mut refs = Vec::new();
        for key in ["SLACK_BOT_TOKEN", "SLACK_APP_TOKEN"] {
            let name = format!("watcher:{watcher}:{key}");
            let cred = db::create_credential(&pool, &owner, &name, vec![0])
                .await
                .unwrap();
            refs.push(
                json!({"name":key,"source_credential_name":name,"source_credential_id":cred.id}),
            );
        }
        let sender_config = json!({"common_install":prior,"credential_lookup_name":refs[0]["source_credential_name"],"slack_replies":{"r":"D2"}});
        if app_first {
            refs.reverse();
        }
        let config = json!({"enabled":true,"common_install":prior,"credential_refs":refs,
            "slack_replies":{"r":"D2"},"slack_routes":{"team":"T1","owner":"U1",
            "dm":{"U1":"D1","U2":"D2","U3":"D3"},"cursors":{"D1":"1","D2":"2","D3":"3"}}});
        let watcher =
            db::update_integration(&pool, &watcher, None, Some(&config.to_string()), None)
                .await
                .unwrap()
                .unwrap();
        let sender = db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent(
                "http",
                "slack-tool",
                &sender_config.to_string(),
                &agent,
            ),
        )
        .await
        .unwrap();
        let (mut proposed, _) =
            slack_patch(&watcher, &json!({"allowed_user_ids":["U3","W4"]})).unwrap();
        proposed["slug"] = json!("slack");
        proposed["prefix"] = json!("slack");
        proposed["revision"] = json!("two");
        let credential = token_id(&watcher.id, &watcher.config, "SLACK_BOT_TOKEN")
            .unwrap()
            .to_string();
        let change = Change {
            watcher: watcher.id.clone(),
            sender: sender.id,
            credential,
            prior,
            proposed,
        };
        Self {
            pool,
            owner,
            agent,
            watcher,
            change,
        }
    }

    async fn ask(&self) -> Option<db::Callback> {
        create(&self.pool, &self.agent, &self.change, "Replace access?")
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn slack_keeps_only_current_pairings_and_advances_their_cursors() {
    let s = Slack::paired(true).await;
    let cb = s.ask().await.unwrap();
    assert_eq!(cb.purpose.as_deref(), Some(SLACK_PURPOSE));
    assert_eq!(cb.target_user_id.as_ref(), Some(&s.owner));
    assert!(matches!(
        resolve(&s.pool, &cb, &s.owner, "Approve").await.unwrap(),
        Some(("Approve", Some(_)))
    ));
    let w = db::get_integration(&s.pool, &s.change.watcher)
        .await
        .unwrap()
        .unwrap();
    let h = db::get_integration(&s.pool, &s.change.sender)
        .await
        .unwrap()
        .unwrap();
    for row in [&w, &h] {
        assert_eq!(row.config["common_install"], s.change.proposed);
        assert!(row.config.get("slack_replies").is_none());
    }
    let routes = &w.config["slack_routes"];
    assert_eq!(routes["team"], "T1");
    assert_eq!(routes["owner"], "U1");
    assert_eq!(routes["dm"], json!({"U1":"D1","U3":"D3"}));
    let cursor = w.config["http_poll"]["cursor"].as_str().unwrap();
    assert_eq!(cursor.split_once('.').unwrap().1.len(), 6);
    assert_eq!(routes["thread_cursors"], routes["cursors"]);
    assert_eq!(routes["cursors"], json!({"D1":cursor,"D3":cursor}));
}

#[tokio::test]
async fn slack_rechecks_both_credential_owners_in_either_order() {
    for (app_first, key) in [(true, "SLACK_APP_TOKEN"), (false, "SLACK_BOT_TOKEN")] {
        let s = Slack::paired(app_first).await;
        let cb = s.ask().await.unwrap();
        let other = db::create_user(&s.pool, "other").await.unwrap();
        sqlx::query("UPDATE credentials SET owner_user_id = ? WHERE name = ?")
            .bind(other.id)
            .bind(format!("watcher:{}:{key}", s.watcher.id))
            .execute(&s.pool)
            .await
            .unwrap();
        assert!(s.ask().await.is_none());
        assert!(matches!(
            resolve(&s.pool, &cb, &s.owner, "Approve").await.unwrap(),
            Some((STALE, None))
        ));
    }
}

#[tokio::test]
async fn slack_requires_explicit_member_ids_and_a_current_pairing() {
    let mut s = Slack::paired(false).await;
    let empty = json!({"allowed_user_ids":[]});
    assert_eq!(slack_patch(&s.watcher, &empty).unwrap().0, empty);
    for invalid in [
        json!({"allow_all":true,"allowed_user_ids":[]}),
        json!({"allowed_user_ids":["*"]}),
        json!({"allowed_user_ids":["U1"]}),
        json!({"allowed_user_ids":["U1\nApprove"]}),
        json!({"allowed_user_ids":["D1"]}),
    ] {
        assert!(slack_patch(&s.watcher, &invalid).is_err());
    }
    let cb = s.ask().await.unwrap();
    s.watcher.config["slack_routes"]["team"] = json!("T9");
    db::update_integration(
        &s.pool,
        &s.watcher.id,
        None,
        Some(&s.watcher.config.to_string()),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        resolve(&s.pool, &cb, &s.owner, "Approve").await.unwrap(),
        Some((STALE, None))
    ));
    s.watcher.config["common_install"]["channel_id"] = json!("D1");
    assert!(slack_patch(&s.watcher, &empty).is_err());
}
