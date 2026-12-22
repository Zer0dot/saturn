use super::*;
use crate::tools::mcp_catalog::discord_destination::tests::Pair;

struct Install {
    pool: SqlitePool,
    agent: String,
    owner: String,
    change: Change,
}

impl Install {
    async fn new() -> Self {
        let prior = json!({"slug":"discord","prefix":"discord","user_id":"42","channel_id":"123"});
        let proposed = json!({"slug":"discord","prefix":"discord","user_id":"42","revision":"new"});
        let mut pair = Pair::install(prior.clone()).await;
        pair.watcher.config["http_poll"] = json!({"cursor":"1","request":{"url":"old"}});
        for row in [&mut pair.watcher, &mut pair.sender] {
            row.config["discord_routes"] = json!({"pin":"123"});
            let config = row.config.to_string();
            db::update_integration(&pair.pool, &row.id, None, Some(&config), None)
                .await
                .unwrap();
        }
        let credential = token_id(&pair.watcher.id, &pair.watcher.config, "DISCORD_BOT_TOKEN");
        let credential = credential.unwrap().to_string();
        Self {
            pool: pair.pool,
            agent: pair.agent,
            owner: pair.owner,
            change: Change {
                watcher: pair.watcher.id,
                sender: pair.sender.id,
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

#[tokio::test]
async fn request_asks_the_token_owner_to_approve_or_deny() {
    let i = Install::new().await;
    let f = crate::tools::dispatch::fixture::Fixture::with_pool(i.pool.clone());
    let mut events = f.events.subscribe();
    let watcher = i.row(&i.change.watcher).await;
    let sender = i.row(&i.change.sender).await;
    let proposed = i.change.proposed.clone();
    let summary = "Allow owner DMs?".to_string();
    let result = request(&f.ctx(&i.agent), &watcher, &sender, proposed, summary).await;
    let ToolResult::Success(result) = result else {
        panic!("request failed");
    };
    let id = result["callback_id"].as_str().unwrap().to_string();
    let created = SystemEvent::CallbackCreated {
        id: id.clone(),
        from: i.agent.clone(),
        to: "user".into(),
    };
    let asked = SystemEvent::AgentAskUser {
        agent_id: i.agent.clone(),
        agent_title: "chat".into(),
        callback_id: id,
        question: "Allow owner DMs?".into(),
        options: vec!["Approve".into(), "Deny".into()],
        sub_questions: Vec::new(),
        target_user: Some(i.owner.clone()),
        purpose: Some(PURPOSE.into()),
    };
    let received = [events.try_recv().unwrap(), events.try_recv().unwrap()];
    assert_eq!(
        received.map(|e| serde_json::to_value(e).unwrap()),
        [created, asked].map(|e| serde_json::to_value(e).unwrap())
    );
}
