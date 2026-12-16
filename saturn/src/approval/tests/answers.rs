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
    sqlx::query("INSERT INTO approval_decisions (id,agent_id,tool,summary,decision,reason,source,created_at) VALUES ('block',?,'bash','','block','','classifier',0)")
        .bind(&id).execute(pool).await.unwrap();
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
    stop: bool,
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
                if self.stop { "stop" } else { "status?" },
            )
            .await;
            if !self.stop {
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
        stop: false,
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
async fn direct_stop_interrupts_judgment_but_ambiguous_lineage_grants_nothing() {
    let (mut env, id) = asker().await;
    bind(&env, &id).await;
    let before = lineage::checkpoint(&env.pool, &id).await.unwrap();
    env.judges.cheap = Some(std::sync::Arc::new(InterruptingJudge {
        pool: env.pool.clone(),
        agent: id.clone(),
        stop: true,
    }));
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &id;
    let args = json!({"command": JUDGED});
    assert_eq!(
        decide(&ctx, "bash", &args).await,
        fail_closed(AUTHORIZATION_CHANGED)
    );
    assert!(!lineage::uninterrupted(&env.pool, &id, &before).await);
    sqlx::query("UPDATE authorization_turns SET origin='' WHERE agent=?")
        .bind(&id)
        .execute(&env.pool)
        .await
        .unwrap();
    let path = env.ws.path().join("note.txt");
    std::fs::write(&path, "note").unwrap();
    assert_eq!(
        decide(&ctx, "read_file", &json!({"path":path})).await,
        Decision::Allow
    );
    assert_eq!(
        decide(
            &ctx,
            "write_file",
            &json!({"path":"new.txt","content":"note"})
        )
        .await,
        Decision::Allow
    );
    let broker = OwnedApproval::from_ctx(&ctx);
    assert_eq!(
        with_broker(broker, decide_brokered(&env.pool, "bash", &args)).await,
        Decision::Allow
    );
}

#[tokio::test]
async fn unreadable_context_is_optional_but_stop_controls_are_not() {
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
    assert_eq!(
        decide(&ctx, "write_file", &args).await,
        fail_closed(CONTROLS_UNAVAILABLE)
    );
}

async fn bind(env: &Env, id: &str) {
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

pub(super) async fn restrict(env: &Env, id: &str, global: bool) {
    use crate::authorization::{store, Edit};
    bind(env, id).await;
    let revision = store::view(&env.pool, "u", Some(id))
        .await
        .unwrap()
        .revision;
    let context = Context {
        grants: vec!["private grant for the demo".into()],
        restrictions: vec!["read only".into()],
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
async fn restrictions_require_independent_review_even_for_static_and_low_risk_effects() {
    use cascade::tests::{FakeJev, FakeLlm};
    for global in [true, false] {
        let (mut env, id) = asker().await;
        restrict(&env, &id, global).await;
        let (judges, llm, _) = fake_judges(
            Some(FakeJev::p(0.01)),
            Some(FakeLlm::new(
                r#"{"allow":false,"reason":"private grant for the demo"}"#,
            )),
            None,
        );
        env.judges = judges;
        let mut ctx = ctx(&env, true);
        ctx.agent_id = &id;
        let write = json!({"path":"note.txt","content":"data"});
        let mut events = env.events.subscribe();
        for (tool, args) in [
            ("write_file", write.clone()),
            ("create_schedule", json!({"message":"report"})),
            ("bash", json!({"command":JUDGED})),
        ] {
            assert!(matches!(
                decide(&ctx, tool, &args).await,
                Decision::Block {
                    source: DecisionSource::Classifier,
                    ..
                }
            ));
        }
        assert_eq!(llm.unwrap().calls(), 3);
        let records = recent_decisions(&env.pool, 10).await.unwrap();
        assert_eq!(records.len(), 3);
        let masked = format!("[LLM judge] {}", cascade::GENERIC_REASON);
        assert!(records.iter().all(|row| row.reason == masked));
        assert!(
            matches!(events.try_recv(),Ok(SystemEvent::ToolBlocked {reason,..}) if reason==masked)
        );
        assert!(records
            .iter()
            .all(|row| row.stage.as_deref() == Some("llm") && row.jev_p == Some(0.01)));
        store_layer(&env, false, SecondLayerModel::Cheap).await;
        assert_eq!(decide(&ctx, "write_file", &write).await, Decision::Allow);
        let rows = recent_decisions(&env.pool, 1).await.unwrap();
        assert_eq!(
            (rows[0].stage.as_deref(), rows[0].jev_p),
            (Some("jev"), Some(0.01))
        );
    }
}

#[tokio::test]
async fn autonomous_drift_does_not_inherit_the_owners_unrelated_turn() {
    let (env, id) = asker().await;
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &id;
    let script = env.ws.path().join("poll.sh");
    std::fs::write(&script, "echo hi").unwrap();
    let command = "sh poll.sh";
    after_allow(&ctx, "create_watcher", &json!({"poll_command":command})).await;
    restrict(&env, &id, true).await;
    std::fs::write(&script, "echo hello").unwrap();
    let (judges, llm, _) = fake_judges(
        Some(cascade::tests::FakeJev::p(0.01)),
        Some(cascade::tests::FakeLlm::allowing()),
        None,
    );
    assert_eq!(
        with_launch_judges(
            judges,
            drift_as(
                &env,
                &id,
                LaunchKind::Watcher,
                command,
                Some(env.ws.path()),
                None
            )
        )
        .await,
        None
    );
    assert_eq!(llm.unwrap().calls(), 0);
    assert_eq!(
        recent_decisions(&env.pool, 1).await.unwrap()[0]
            .stage
            .as_deref(),
        Some("jev")
    );
}
