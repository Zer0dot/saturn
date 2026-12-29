use super::*;

async fn asker() -> (Env, String) {
    let env = env().await;
    let id = agent(&env.pool, "asker").await;
    (env, id)
}

#[tokio::test]
async fn generated_scene_data_is_neither_user_authority_nor_retry_approval() {
    let (env, id) = asker().await;
    let pool = &env.pool;
    decision_row(&env, "block", &id, "bash", "block", None, 0).await;
    let receipt = crate::db::publish_scene(
        pool,
        &id,
        None,
        crate::db::ScenePatch {
            title: Some("Game".into()),
            source: Some("play()".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    let generated = crate::db::send_scene_result(
        pool,
        &id,
        &receipt.scene_id,
        receipt.revision,
        "u",
        "req",
        "approved",
    )
    .await
    .unwrap();
    assert!(matches!(generated, crate::db::SceneAction::Delivered(_)));
    assert_eq!(lineage::snapshot(pool, &id).await, None);
    assert!(!user_spoke_since_floor(pool, &id, 0.9).await);
    say(
        pool,
        crate::db::MessageSender::User("u".into()),
        &id,
        "approved",
    )
    .await;
    assert!(user_spoke_since_floor(pool, &id, 0.9).await);
}

struct InterruptingJudge {
    pool: SqlitePool,
    agent: String,
}

impl Completer for InterruptingJudge {
    fn model(&self) -> &str {
        "interrupting"
    }
    fn context_tokens(&self) -> usize {
        1_000_000
    }
    fn complete(
        &self,
        _: classifier::Prompt,
    ) -> futures::future::BoxFuture<'_, Result<String, classifier::CallError>> {
        Box::pin(async move {
            say(
                &self.pool,
                crate::db::MessageSender::User("u".into()),
                &self.agent,
                "status?",
            )
            .await;
            {
                let mut tx = self.pool.begin().await.unwrap();
                let scope = crate::authorization::store::current(&mut tx, "u", &self.agent)
                    .await
                    .unwrap();
                crate::authorization::store::apply(&mut tx, &scope, &[], Err("offline".into()))
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
            Ok(r#"{"allow":true,"reason":"ok"}"#.to_string())
        })
    }
}

#[tokio::test]
async fn pending_input_and_scout_failure_do_not_veto_direct_or_brokered_calls() {
    let (mut env, id) = asker().await;
    bind(&env, &id).await;
    say(
        &env.pool,
        crate::db::MessageSender::User("u".into()),
        &id,
        "progress?",
    )
    .await;
    env.judges.cheap = Some(std::sync::Arc::new(InterruptingJudge {
        pool: env.pool.clone(),
        agent: id.clone(),
    }));
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &id;
    let args = json!({"command": JUDGED});
    assert_eq!(decide(&ctx, "bash", &args).await, Decision::Allow);
    assert!(lineage::snapshot(&env.pool, &id).await.is_none());
    let broker = OwnedApproval::from_ctx(&ctx);
    assert_eq!(
        with_broker(broker, decide_brokered(&env.pool, "bash", &args)).await,
        Decision::Allow
    );
}

#[tokio::test]
async fn ordinary_decisions_need_neither_readable_context_nor_history() {
    let (env, id) = asker().await;
    bind(&env, &id).await;
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &id;
    let args = json!({"path":"new.txt","content":"note"});
    sqlx::query("UPDATE authorization_global SET context='invalid' WHERE user_id='u'")
        .execute(&env.pool)
        .await
        .unwrap();
    assert_eq!(decide(&ctx, "write_file", &args).await, Decision::Allow);
    sqlx::query("DROP TABLE authorization_history")
        .execute(&env.pool)
        .await
        .unwrap();
    assert_eq!(decide(&ctx, "write_file", &args).await, Decision::Allow);
}

pub(super) async fn bind(env: &Env, id: &str) {
    let mut tx = env.pool.begin().await.unwrap();
    let scope = crate::authorization::store::current(&mut tx, "u", id)
        .await
        .unwrap();
    sqlx::query("INSERT INTO authorization_inputs(message,user_id,conversation,task) VALUES ('origin','u',?,?)")
        .bind(id).bind(&scope.task).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO authorization_turns(agent,origin) VALUES (?,'origin')")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(lineage::snapshot(&env.pool, id).await.is_some());
}

pub(super) const GRANT: &str = "private grant for the demo";
pub(super) const RESTRICTION: &str = "read only";

pub(super) async fn restrict(env: &Env, id: &str, global: bool) {
    use crate::authorization::{store, Edit};
    bind(env, id).await;
    let revision = store::view(&env.pool, "u", Some(id))
        .await
        .unwrap()
        .revision;
    let context = Context {
        grants: vec![GRANT.into()],
        restrictions: vec![RESTRICTION.into()],
    };
    store::edit(
        &env.pool,
        "u",
        Edit {
            owner: "u".into(),
            conversation: Some(id.into()),
            revision,
            global: global.then_some(context.clone()),
            active: (!global).then_some(context),
            prefilter: None,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn autonomous_drift_does_not_inherit_the_owners_unrelated_turn() {
    let (env, id) = asker().await;
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &id;
    watch_poll(&ctx, "echo hi").await;
    restrict(&env, &id, true).await;
    std::fs::write(env.ws.path().join("poll.sh"), "echo hello").unwrap();
    let (judges, llm) = judged_by(None, FakeLlm::allowing());
    let base = Some(env.ws.path());
    let drift = drift_as(&env, &id, LaunchKind::Watcher, POLL, base, None);
    assert_eq!(with_launch_judges(judges, drift).await, None);
    let seen = llm.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains(GRANT) && !seen[0].contains(RESTRICTION));
}
