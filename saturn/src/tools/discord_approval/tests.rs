use super::*;

struct Install {
    pool: SqlitePool,
    agent: String,
    owner: String,
    change: Change,
}

impl Install {
    async fn new() -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "chat", None, None, None, None, None, None, false)
            .await
            .unwrap()
            .id;
        let owner = db::create_user(&pool, "owner").await.unwrap().id;
        let prior = json!({"slug":"discord","prefix":"discord","user_id":"42","channel_id":"123"});
        let proposed = json!({"slug":"discord","prefix":"discord","user_id":"42","revision":"new"});
        let watcher = db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent("watcher", "discord-watcher", "{}", &agent),
        )
        .await
        .unwrap()
        .id;
        let name = format!("watcher:{watcher}:DISCORD_BOT_TOKEN");
        let credential = db::create_credential(&pool, &owner, &name, vec![0])
            .await
            .unwrap()
            .id;
        let config = json!({"enabled":true,"common_install":prior,"http_poll":{"cursor":"1","request":{"url":"old"}},"discord_routes":{"pin":"123"},
            "credential_refs":[{"name":"DISCORD_BOT_TOKEN","source_credential_id":credential,"source_credential_name":name}]});
        db::update_integration(&pool, &watcher, None, Some(&config.to_string()), None)
            .await
            .unwrap();
        let config = json!({"common_install":prior,"credential_lookup_name":name,"discord_routes":{"pin":"123"}});
        let sender = db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent(
                "http",
                "discord-tool",
                &config.to_string(),
                &agent,
            ),
        )
        .await
        .unwrap()
        .id;
        Self {
            pool,
            agent,
            owner,
            change: Change {
                watcher,
                sender,
                credential,
                prior,
                proposed,
            },
        }
    }

    async fn ask(&self) -> db::Callback {
        create(&self.pool, &self.agent, &self.change, "Allow owner DMs?")
            .await
            .unwrap()
            .unwrap()
    }

    async fn row(&self, id: &str) -> Integration {
        db::get_integration(&self.pool, id).await.unwrap().unwrap()
    }
}

#[tokio::test]
async fn only_the_token_owner_can_decide_and_denial_cannot_be_replayed() {
    let i = Install::new().await;
    let cb = i.ask().await;
    assert_eq!(cb.target_user_id.as_ref(), Some(&i.owner));
    for (user, answer, result) in [
        ("other", "Approve", None),
        (i.owner.as_str(), "Deny", Some("Deny")),
        (&i.owner, "Approve", None),
    ] {
        assert_eq!(
            resolve(&i.pool, &cb, user, answer)
                .await
                .unwrap()
                .map(|r| r.0),
            result
        );
    }
    for id in [&i.change.watcher, &i.change.sender] {
        assert_eq!(i.row(id).await.config["common_install"], i.change.prior);
    }
}

#[tokio::test]
async fn approval_resets_both_routes_and_invalidates_parallel_requests() {
    let i = Install::new().await;
    let cb = i.ask().await;
    let stale = i.ask().await;
    for (request, answer) in [(&cb, "Approve"), (&stale, STALE)] {
        assert_eq!(
            resolve(&i.pool, request, &i.owner, "Approve")
                .await
                .unwrap()
                .unwrap()
                .0,
            answer
        );
    }
    let w = i.row(&i.change.watcher).await;
    let s = i.row(&i.change.sender).await;
    for row in [&w, &s] {
        let mut expected = i.change.proposed.clone();
        expected["since"] = w.config["http_poll"]["cursor"].clone();
        assert_eq!(row.config["common_install"], expected);
        assert!(row.config.get("discord_routes").is_none());
    }
    let url = discord::messages("42").unwrap();
    assert_eq!(s.config["url"], url);
    assert_eq!(
        w.config["http_poll"]["request"]["url"],
        format!("{url}?limit=100&after={{{{cursor}}}}")
    );
    assert!(w.next_fire_at.is_some());
    assert!(
        w.config["http_poll"]["cursor"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 1
    );
}

#[tokio::test]
async fn sender_write_failure_rolls_back_watcher_and_callback_claim() {
    let i = Install::new().await;
    let cb = i.ask().await;
    sqlx::query("CREATE TRIGGER block_sender BEFORE UPDATE ON integrations WHEN OLD.kind='http' BEGIN SELECT RAISE(ABORT,'unavailable'); END").execute(&i.pool).await.unwrap();
    assert!(resolve(&i.pool, &cb, &i.owner, "Approve").await.is_err());
    assert_eq!(
        i.row(&i.change.watcher).await.config["common_install"],
        i.change.prior
    );
    assert_eq!(
        db::get_callback(&i.pool, &cb.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );
}

#[tokio::test]
async fn approval_rechecks_credential_ownership() {
    let i = Install::new().await;
    let cb = i.ask().await;
    let new_owner = db::create_user(&i.pool, "other").await.unwrap();
    sqlx::query("UPDATE credentials SET owner_user_id = ? WHERE id = ?")
        .bind(new_owner.id)
        .bind(&i.change.credential)
        .execute(&i.pool)
        .await
        .unwrap();
    assert!(matches!(
        resolve(&i.pool, &cb, &i.owner, "Approve").await.unwrap(),
        Some((STALE, None))
    ));
    for id in [&i.change.watcher, &i.change.sender] {
        assert_eq!(i.row(id).await.config["common_install"], i.change.prior);
    }
}
